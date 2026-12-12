// SPDX-License-Identifier: MIT
// Copyright (C) 2026 Myelin developers

//! Embeddable composition root for continuous Myelin sessions.
//!
//! This crate contains integration adapters and service lifecycle policy. It
//! is not a daemon and owns no consensus, execution, storage, or CKB evidence
//! business rules.

mod admission;
pub use admission::{
    AdmissionContext, BatchAdmission, RecoverabilityAdmission, RecoveryAnchor, RecoveryEvidence, RecoveryEvidenceSource,
    RecoveryEvidenceVerifier, UnrestrictedAdmission,
};

use async_trait::async_trait;
use futures::FutureExt;
use myelin_consensus::{
    ConsensusCatalog, ConsensusConfig, ConsensusError, ConsensusModuleDescriptor, EncodedConsensusMessage, FinalityProof, MyelinBlock,
    SelectedConsensus,
};
use myelin_session::{
    ApplicationProfile, BlockRequest, EvidencePipelineDescriptor, EvidenceReceipt, EvidenceRecord, EvidenceStage, FinalityVerifier,
    Hash32, OutboxCursor, OutboxMessage, PendingDelivery, PreparedBlock, SessionChain, SessionConfig, SessionError, SessionHead,
    SessionStore, StoreError, TransitionExecutor, VerifiedFinality,
};
use myelin_session_network::{MessageClass, MessageType, NetworkBinding};
use std::{
    collections::{HashMap, VecDeque},
    future::Future,
    panic::AssertUnwindSafe,
    sync::Arc,
    time::Duration,
};

/// Top-level adapter from the registered consensus catalog to the
/// session-owned deterministic finality port.
#[derive(Clone, Debug)]
pub struct RegisteredFinalityVerifier {
    consensus: SelectedConsensus,
}

impl RegisteredFinalityVerifier {
    /// Build one exact compiled-in module from strict consensus config.
    pub fn new(config: ConsensusConfig) -> Result<Self, RuntimeError> {
        Ok(Self { consensus: ConsensusCatalog::build(config)? })
    }

    /// Exact selected engine for an in-process trusted driver. Session commit
    /// code still accepts only the verifier port.
    pub fn selected_consensus(&self) -> &SelectedConsensus {
        &self.consensus
    }
}

impl FinalityVerifier for RegisteredFinalityVerifier {
    fn descriptor(&self) -> ConsensusModuleDescriptor {
        self.consensus.module_descriptor()
    }

    fn verify(&self, block: &MyelinBlock, proof: &FinalityProof) -> Result<VerifiedFinality, ConsensusError> {
        let finalised = self.consensus.finalise_with_proof(block.clone(), proof.clone())?;
        Ok(VerifiedFinality { block_hash: finalised.block_hash, consensus_module_commitment: self.consensus.module_commitment() })
    }
}

/// Three identities that must be copied into a session config before genesis.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ConsensusBinding {
    pub consensus_kind: myelin_consensus::ConsensusKind,
    pub consensus_config_commitment: Hash32,
    pub consensus_module_commitment: Hash32,
    pub consensus_wal_schema_hash: Hash32,
}

impl ConsensusBinding {
    /// Derive an immutable binding from one validated registered config.
    pub fn from_config(config: ConsensusConfig) -> Result<Self, RuntimeError> {
        let verifier = RegisteredFinalityVerifier::new(config)?;
        let descriptor = verifier.descriptor();
        Ok(Self {
            consensus_kind: descriptor.consensus_kind,
            consensus_config_commitment: descriptor.config_commitment,
            consensus_module_commitment: descriptor.commitment(),
            consensus_wal_schema_hash: descriptor.wal_schema_hash,
        })
    }

    /// Check that a session config was bound explicitly before persistence.
    pub fn verify_session_config(&self, config: &SessionConfig) -> Result<(), RuntimeError> {
        if config.consensus_kind != self.consensus_kind
            || config.consensus_config_commitment != self.consensus_config_commitment
            || config.consensus_module_commitment != self.consensus_module_commitment
            || config.consensus_wal_schema_hash != self.consensus_wal_schema_hash
        {
            return Err(RuntimeError::Binding("session config does not match the selected registered consensus module".to_owned()));
        }
        Ok(())
    }

    /// Build the transport binding for this exact genesis-bound module.
    pub const fn network_binding(&self, session_id: Hash32) -> NetworkBinding {
        NetworkBinding { session_id, consensus_module_commitment: self.consensus_module_commitment }
    }
}

/// Adapt an owner-encoded consensus frame to the module-neutral transport
/// namespace. The transport never interprets `type_tag` or `payload`.
pub const fn consensus_message_type(message: &EncodedConsensusMessage) -> MessageType {
    MessageType::new(MessageClass::Consensus, message.format_version, message.type_tag)
}

/// External evidence producer paired with a local verifier. Collection may
/// talk to a node or service; acceptance always runs through `verify_evidence`
/// against the exact message, stage, and previous receipt.
#[async_trait]
pub trait EvidenceAdapter: Send + Sync + 'static {
    fn descriptor(&self) -> EvidencePipelineDescriptor;

    async fn collect_evidence(
        &self,
        message: &OutboxMessage,
        stage: &EvidenceStage,
        previous: Option<&EvidenceReceipt>,
    ) -> Result<Vec<u8>, EvidenceAdapterError>;

    fn verify_evidence(
        &self,
        message: &OutboxMessage,
        stage: &EvidenceStage,
        previous: Option<&EvidenceReceipt>,
        evidence: &[u8],
    ) -> Result<(), EvidenceAdapterError>;
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct EvidenceAdapterError {
    pub message: String,
}

impl EvidenceAdapterError {
    pub fn new(message: impl Into<String>) -> Self {
        Self { message: message.into() }
    }
}

/// Result of one monotonic receipt-stage transition.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EvidenceAdvance {
    pub session_id: Hash32,
    pub message_id: Hash32,
    pub pipeline_commitment: Hash32,
    pub accepted_stage: String,
    pub revision: u64,
    pub complete: bool,
}

/// One message-local evidence attempt that did not advance. Adapter failures
/// and compare-and-swap races stay attached to their message so unrelated
/// outbox work can continue; durable corruption and configuration errors still
/// fail the whole batch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EvidenceFailure {
    pub session_id: Hash32,
    pub message_id: Hash32,
    pub topic: String,
    pub error: EvidenceFailureKind,
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum EvidenceFailureKind {
    #[error(transparent)]
    Adapter(EvidenceAdapterError),
    #[error("concurrent evidence update: {0}")]
    Conflict(String),
}

/// Observable result of one bounded outbox scan.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[must_use = "check individual evidence failures before reporting progress"]
pub struct EvidenceBatch {
    /// Includes unregistered topics. A scan with no advances can still have work left.
    pub scanned: usize,
    pub advances: Vec<EvidenceAdvance>,
    pub failures: Vec<EvidenceFailure>,
}

struct RegisteredEvidenceAdapter {
    descriptor: EvidencePipelineDescriptor,
    adapter: Arc<dyn EvidenceAdapter>,
}

impl RegisteredEvidenceAdapter {
    fn check_descriptor(&self) -> Result<(), EvidenceRuntimeError> {
        if self.adapter.descriptor() != self.descriptor {
            return Err(EvidenceRuntimeError::Registration("evidence adapter changed its registered pipeline descriptor".into()));
        }
        Ok(())
    }
}

/// Crash-resumable evidence worker over the session outbox.
pub struct EvidenceRuntime<S: SessionStore> {
    store: Arc<S>,
    adapters: HashMap<String, RegisteredEvidenceAdapter>,
    // Scheduling hints only. Restarting a pass never resets durable receipts.
    cursors: std::sync::Mutex<HashMap<Hash32, OutboxCursor>>,
}

impl<S: SessionStore> EvidenceRuntime<S> {
    pub fn new(store: Arc<S>) -> Self {
        Self { store, adapters: HashMap::new(), cursors: Default::default() }
    }

    pub fn register(&mut self, adapter: Arc<dyn EvidenceAdapter>) -> Result<(), EvidenceRuntimeError> {
        let descriptor = adapter.descriptor();
        descriptor.validate()?;
        if self.adapters.contains_key(&descriptor.topic) {
            return Err(EvidenceRuntimeError::Registration(format!(
                "an evidence adapter is already registered for topic {}",
                descriptor.topic
            )));
        }
        self.adapters.insert(descriptor.topic.clone(), RegisteredEvidenceAdapter { descriptor, adapter });
        Ok(())
    }

    /// Advance at most one stage for each pending message whose topic has a
    /// registered evidence adapter. Unrelated outbox topics are left alone.
    /// Adapter failures and CAS races are returned per message without blocking
    /// other registered topics; configuration or durable-state errors fail the
    /// scan.
    pub async fn advance_pending(&self, session_id: Hash32, limit: usize) -> Result<EvidenceBatch, EvidenceRuntimeError> {
        if limit == 0 {
            return Ok(EvidenceBatch::default());
        }
        let cursor = self.cursors.lock().expect("cursor lock").get(&session_id).copied();
        let mut page = self.store.pending_outbox_page(session_id, cursor, limit)?;
        if page.deliveries.is_empty() && cursor.is_some() {
            // Wrap only after an empty read. Never process a message twice in one call.
            page = self.store.pending_outbox_page(session_id, None, limit)?;
        }
        let mut batch = EvidenceBatch { scanned: page.deliveries.len(), ..Default::default() };
        for delivery in page.deliveries {
            if !self.adapters.contains_key(&delivery.message.topic) {
                continue;
            }
            let message_id = delivery.message.id;
            let topic = delivery.message.topic.clone();
            let error = match self.advance_delivery(session_id, delivery).await {
                Ok(advance) => {
                    batch.advances.push(advance);
                    continue;
                }
                Err(EvidenceRuntimeError::Adapter(error)) => EvidenceFailureKind::Adapter(error),
                Err(EvidenceRuntimeError::Store(StoreError::Conflict(reason))) => EvidenceFailureKind::Conflict(reason),
                Err(error) => return Err(error),
            };
            batch.failures.push(EvidenceFailure { session_id, message_id, topic, error });
        }
        // A slower overlapping scan must not rewind another worker's progress.
        // No lock crosses store I/O, adapter code or an await.
        let mut cursors = self.cursors.lock().expect("cursor lock");
        if cursors.get(&session_id).copied() == cursor {
            if let Some(next) = page.next {
                cursors.insert(session_id, next);
            } else {
                cursors.remove(&session_id);
            }
        }
        Ok(batch)
    }

    pub async fn advance_delivery(
        &self,
        session_id: Hash32,
        delivery: PendingDelivery,
    ) -> Result<EvidenceAdvance, EvidenceRuntimeError> {
        let registered = self
            .adapters
            .get(&delivery.message.topic)
            .ok_or_else(|| EvidenceRuntimeError::Registration(format!("no evidence adapter for topic {}", delivery.message.topic)))?;
        registered.check_descriptor()?;
        let descriptor = &registered.descriptor;
        let adapter = &registered.adapter;
        let current = self.store.load_evidence(session_id, delivery.message.id)?;
        if let Some(record) = &current {
            record.validate_for(session_id, &delivery.message, descriptor)?;
            if record.is_complete() {
                return self.report_advance(record);
            }
        }
        let stage_index = current.as_ref().map_or(0, |record| record.receipts.len());
        let stage = descriptor
            .stages
            .get(stage_index)
            .ok_or_else(|| EvidenceRuntimeError::Registration("pipeline has no next stage".to_owned()))?;
        let previous = current.as_ref().and_then(EvidenceRecord::latest_receipt);
        // Configuration drift remains fatal even if the same call returns a
        // transient error. Check it before classifying the adapter result.
        let collected = adapter.collect_evidence(&delivery.message, stage, previous).await;
        registered.check_descriptor()?;
        let evidence = collected?;
        let verified = adapter.verify_evidence(&delivery.message, stage, previous, &evidence);
        registered.check_descriptor()?;
        verified?;
        let previous_commitment = current
            .as_ref()
            .and_then(EvidenceRecord::latest_receipt)
            .map_or([0; 32], |receipt| receipt.commitment(descriptor.commitment(), delivery.message.commitment()));
        // The descriptor and stage are pinned. A bad evidence size belongs
        // to this adapter response, not to durable storage.
        let receipt = EvidenceReceipt::new(descriptor, stage_index, previous_commitment, evidence)
            .map_err(|err| EvidenceAdapterError::new(err.to_string()))?;
        let record = EvidenceRecord::append(current.as_ref(), session_id, &delivery.message, descriptor, receipt)?;
        match self.store.compare_and_set_evidence(current.as_ref().map(|value| value.revision), &record) {
            Ok(()) => self.report_advance(&record),
            Err(conflict @ StoreError::Conflict(_)) => {
                // A competing worker may already have persisted and ACKed the
                // terminal stage. Report only what is actually durable.
                if let Some(winner) = self.store.load_evidence(session_id, delivery.message.id)? {
                    winner.validate_for(session_id, &delivery.message, descriptor)?;
                    if winner.is_complete() {
                        return self.report_advance(&winner);
                    }
                }
                Err(conflict.into())
            }
            Err(error) => Err(error.into()),
        }
    }

    fn report_advance(&self, record: &EvidenceRecord) -> Result<EvidenceAdvance, EvidenceRuntimeError> {
        if record.is_complete() {
            self.store.acknowledge_outbox(record.session_id, record.message_id)?;
        }
        Ok(EvidenceAdvance {
            session_id: record.session_id,
            message_id: record.message_id,
            pipeline_commitment: record.descriptor.commitment(),
            accepted_stage: record.latest_receipt().expect("validated evidence record").stage_name.clone(),
            revision: record.revision,
            complete: record.is_complete(),
        })
    }
}

#[derive(Debug, thiserror::Error)]
pub enum EvidenceRuntimeError {
    #[error(transparent)]
    Session(#[from] SessionError),
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    Adapter(#[from] EvidenceAdapterError),
    #[error("invalid evidence runtime registration: {0}")]
    Registration(String),
}

/// Service importance used by health enforcement.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ServiceCriticality {
    /// Failure stops every service and prevents further writes.
    Critical,
    /// Failure is reported for an embedding application to restart.
    Restartable,
    /// Failure is reported but does not stop critical services.
    Optional,
}

/// Runtime-independent service health.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ServiceHealth {
    Starting,
    Ready,
    Degraded(String),
    Stopped,
    Failed(String),
}

/// One health result returned to operators/embedding applications.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServiceHealthReport {
    pub name: String,
    pub criticality: ServiceCriticality,
    pub health: ServiceHealth,
}

/// Small host-owned lifecycle contract. Domain ports do not expose channels,
/// Tokio handles, or process-management details.
#[async_trait]
pub trait ManagedService: Send + Sync + 'static {
    async fn start(&self) -> Result<(), ManagedServiceError>;
    async fn await_ready(&self) -> Result<(), ManagedServiceError>;
    async fn stop(&self) -> Result<(), ManagedServiceError>;
    fn health(&self) -> ServiceHealth;
}

/// Structured service-local lifecycle failure.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct ManagedServiceError {
    pub message: String,
}

impl ManagedServiceError {
    pub fn new(message: impl Into<String>) -> Self {
        Self { message: message.into() }
    }
}

struct RegisteredService {
    name: String,
    dependencies: Vec<String>,
    criticality: ServiceCriticality,
    service: Arc<dyn ManagedService>,
}

/// Explicit dependency-ordered, panic-contained service supervisor.
pub struct ServiceSupervisor {
    registrations: Vec<RegisteredService>,
    started: Vec<usize>,
    startup_failures: HashMap<usize, String>,
    lifecycle_timeout: Duration,
}

impl ServiceSupervisor {
    pub fn new(lifecycle_timeout: Duration) -> Result<Self, RuntimeError> {
        if lifecycle_timeout.is_zero() {
            return Err(RuntimeError::Topology("lifecycle timeout must not be zero".to_owned()));
        }
        Ok(Self { registrations: Vec::new(), started: Vec::new(), startup_failures: HashMap::new(), lifecycle_timeout })
    }

    /// Register a service and its explicit readiness dependencies.
    pub fn register(
        &mut self,
        name: impl Into<String>,
        dependencies: Vec<String>,
        criticality: ServiceCriticality,
        service: Arc<dyn ManagedService>,
    ) -> Result<(), RuntimeError> {
        let name = name.into();
        if name.is_empty() || self.registrations.iter().any(|registered| registered.name == name) {
            return Err(RuntimeError::Topology("service names must be non-empty and unique".to_owned()));
        }
        if dependencies.iter().any(|dependency| dependency.is_empty() || dependency == &name) {
            return Err(RuntimeError::Topology(format!("service {name} has an invalid dependency")));
        }
        self.registrations.push(RegisteredService { name, dependencies, criticality, service });
        Ok(())
    }

    /// Start and await readiness in a deterministic topological order.
    pub async fn start_all(&mut self) -> Result<Vec<String>, RuntimeError> {
        if !self.started.is_empty() {
            return Err(RuntimeError::Topology("services are already started".to_owned()));
        }
        self.startup_failures.clear();
        let order = self.topological_order()?;
        for index in order {
            let dependencies_ready = self.registrations[index].dependencies.iter().all(|dependency| {
                self.registrations
                    .iter()
                    .position(|registered| &registered.name == dependency)
                    .is_some_and(|dependency_index| self.started.contains(&dependency_index))
            });
            if !dependencies_ready {
                let error = RuntimeError::Service {
                    name: self.registrations[index].name.clone(),
                    phase: "dependency-readiness",
                    message: "one or more dependencies did not become ready".to_owned(),
                };
                if self.registrations[index].criticality == ServiceCriticality::Critical {
                    self.stop_started_best_effort().await;
                    return Err(error);
                }
                self.startup_failures.insert(index, error.to_string());
                continue;
            }

            let name = self.registrations[index].name.clone();
            let criticality = self.registrations[index].criticality;
            let service = Arc::clone(&self.registrations[index].service);
            if let Err(error) = run_phase(&name, "start", self.lifecycle_timeout, service.start()).await {
                let _ = run_phase(&name, "stop-after-start-failure", self.lifecycle_timeout, service.stop()).await;
                if criticality == ServiceCriticality::Critical {
                    self.stop_started_best_effort().await;
                    return Err(error);
                }
                self.startup_failures.insert(index, error.to_string());
                continue;
            }

            self.started.push(index);
            if let Err(error) = run_phase(&name, "ready", self.lifecycle_timeout, service.await_ready()).await {
                if criticality == ServiceCriticality::Critical {
                    self.stop_started_best_effort().await;
                    return Err(error);
                }
                self.started.pop();
                let _ = run_phase(&name, "stop-after-readiness-failure", self.lifecycle_timeout, service.stop()).await;
                self.startup_failures.insert(index, error.to_string());
            }
        }
        Ok(self.started.iter().map(|index| self.registrations[*index].name.clone()).collect())
    }

    /// Stop in reverse dependency order with bounded, panic-contained calls.
    pub async fn stop_all(&mut self) -> Result<Vec<String>, RuntimeError> {
        let mut stopped = Vec::new();
        let mut first_error = None;
        while let Some(index) = self.started.pop() {
            let registered = &self.registrations[index];
            match run_phase(&registered.name, "stop", self.lifecycle_timeout, registered.service.stop()).await {
                Ok(()) => stopped.push(registered.name.clone()),
                Err(error) => {
                    if first_error.is_none() {
                        first_error = Some(error);
                    }
                }
            }
        }
        match first_error {
            Some(error) => {
                self.startup_failures.clear();
                Err(error)
            }
            None => {
                self.startup_failures.clear();
                Ok(stopped)
            }
        }
    }

    /// Snapshot health and fail closed if a critical service is not ready.
    pub async fn enforce_health(&mut self) -> Result<Vec<ServiceHealthReport>, RuntimeError> {
        let reports = self.health_reports();
        let failed_critical = reports
            .iter()
            .find(|report| report.criticality == ServiceCriticality::Critical && !matches!(report.health, ServiceHealth::Ready));
        if let Some(failed) = failed_critical {
            let name = failed.name.clone();
            let health = failed.health.clone();
            let _ = self.stop_all().await;
            return Err(RuntimeError::CriticalService { name, health });
        }
        Ok(reports)
    }

    fn health_reports(&self) -> Vec<ServiceHealthReport> {
        self.registrations
            .iter()
            .enumerate()
            .map(|(index, registered)| ServiceHealthReport {
                name: registered.name.clone(),
                criticality: registered.criticality,
                health: self.startup_failures.get(&index).map_or_else(
                    || {
                        std::panic::catch_unwind(AssertUnwindSafe(|| registered.service.health()))
                            .unwrap_or_else(|_| ServiceHealth::Failed("health probe panicked".to_owned()))
                    },
                    |failure| ServiceHealth::Failed(failure.clone()),
                ),
            })
            .collect()
    }

    fn critical_health_failure(&self) -> Option<(String, ServiceHealth)> {
        self.health_reports()
            .into_iter()
            .find(|report| report.criticality == ServiceCriticality::Critical && !matches!(report.health, ServiceHealth::Ready))
            .map(|report| (report.name, report.health))
    }

    fn topological_order(&self) -> Result<Vec<usize>, RuntimeError> {
        let indexes =
            self.registrations.iter().enumerate().map(|(index, service)| (service.name.as_str(), index)).collect::<HashMap<_, _>>();
        let mut indegree = vec![0_usize; self.registrations.len()];
        let mut dependents = vec![Vec::new(); self.registrations.len()];
        for (index, service) in self.registrations.iter().enumerate() {
            for dependency in &service.dependencies {
                let Some(dependency_index) = indexes.get(dependency.as_str()).copied() else {
                    return Err(RuntimeError::Topology(format!("service {} depends on unknown service {dependency}", service.name)));
                };
                indegree[index] += 1;
                dependents[dependency_index].push(index);
            }
        }
        let mut ready =
            indegree.iter().enumerate().filter_map(|(index, degree)| (*degree == 0).then_some(index)).collect::<VecDeque<_>>();
        let mut order = Vec::with_capacity(self.registrations.len());
        while let Some(index) = ready.pop_front() {
            order.push(index);
            for dependent in &dependents[index] {
                indegree[*dependent] -= 1;
                if indegree[*dependent] == 0 {
                    ready.push_back(*dependent);
                }
            }
        }
        if order.len() != self.registrations.len() {
            return Err(RuntimeError::Topology("service dependency graph contains a cycle".to_owned()));
        }
        Ok(order)
    }

    async fn stop_started_best_effort(&mut self) {
        while let Some(index) = self.started.pop() {
            let registered = &self.registrations[index];
            let _ = run_phase(&registered.name, "stop-after-failure", self.lifecycle_timeout, registered.service.stop()).await;
        }
    }
}

async fn run_phase<F>(name: &str, phase: &'static str, timeout: Duration, future: F) -> Result<(), RuntimeError>
where
    F: Future<Output = Result<(), ManagedServiceError>> + Send,
{
    let future = AssertUnwindSafe(future).catch_unwind();
    match tokio::time::timeout(timeout, future).await {
        Ok(Ok(Ok(()))) => Ok(()),
        Ok(Ok(Err(error))) => Err(RuntimeError::Service { name: name.to_owned(), phase, message: error.to_string() }),
        Ok(Err(_)) => Err(RuntimeError::Service { name: name.to_owned(), phase, message: "service panicked".to_owned() }),
        Err(_) => Err(RuntimeError::Service { name: name.to_owned(), phase, message: "lifecycle call timed out".to_owned() }),
    }
}

/// Continuous session plus its explicitly managed host services.
pub struct RuntimeHost<E: TransitionExecutor, S: SessionStore> {
    chain: SessionChain<E, S>,
    supervisor: ServiceSupervisor,
    writer_enabled: bool,
    admission: Arc<dyn BatchAdmission>,
}

impl<E: TransitionExecutor, S: SessionStore> RuntimeHost<E, S> {
    pub fn create(
        session_config: SessionConfig,
        consensus_config: ConsensusConfig,
        executor: E,
        store: Arc<S>,
        supervisor: ServiceSupervisor,
        admission: Arc<dyn BatchAdmission>,
    ) -> Result<Self, RuntimeError> {
        let verifier = Arc::new(RegisteredFinalityVerifier::new(consensus_config)?);
        let descriptor = verifier.descriptor();
        ConsensusBinding {
            consensus_kind: descriptor.consensus_kind,
            consensus_config_commitment: descriptor.config_commitment,
            consensus_module_commitment: descriptor.commitment(),
            consensus_wal_schema_hash: descriptor.wal_schema_hash,
        }
        .verify_session_config(&session_config)?;
        let chain = SessionChain::create(session_config, verifier, executor, store)?;
        Ok(Self { chain, supervisor, writer_enabled: false, admission })
    }

    pub fn recover(
        session_id: Hash32,
        expected_application_profile: ApplicationProfile,
        consensus_config: ConsensusConfig,
        executor: E,
        store: Arc<S>,
        supervisor: ServiceSupervisor,
        admission: Arc<dyn BatchAdmission>,
    ) -> Result<Self, RuntimeError> {
        let verifier = Arc::new(RegisteredFinalityVerifier::new(consensus_config)?);
        let chain = SessionChain::recover(session_id, &expected_application_profile, verifier, executor, store)?;
        Ok(Self { chain, supervisor, writer_enabled: false, admission })
    }

    pub fn chain(&self) -> &SessionChain<E, S> {
        &self.chain
    }

    /// Configure an operational policy before starting services. Recovery must
    /// reinstall the same deployment policy before opening the writer.
    pub fn set_admission(&mut self, admission: Arc<dyn BatchAdmission>) -> Result<(), RuntimeError> {
        if self.writer_enabled {
            return Err(RuntimeError::Admission("stop services before changing admission policy".to_owned()));
        }
        self.admission = admission;
        Ok(())
    }

    /// No mutable chain escape is exposed: every host write crosses this gate.
    fn check_writer(&mut self) -> Result<(), RuntimeError> {
        if !self.writer_enabled {
            return Err(RuntimeError::WriterDisabled);
        }
        if let Some((name, health)) = self.supervisor.critical_health_failure() {
            self.writer_enabled = false;
            return Err(RuntimeError::CriticalService { name, health });
        }
        Ok(())
    }

    pub fn prepare_block(&mut self, request: BlockRequest) -> Result<PreparedBlock<E>, RuntimeError> {
        self.check_writer()?;
        self.admission
            .check(&AdmissionContext { base_head: self.chain.head(), transaction_count: request.transactions.len() })
            .map_err(RuntimeError::Admission)?;
        Ok(self.chain.prepare_block(request)?)
    }

    /// Producer adapters must pass the candidate's construction head here
    /// while holding their single-writer lock. No silent rebasing is allowed.
    pub fn prepare_block_at(&mut self, base_head: &SessionHead, request: BlockRequest) -> Result<PreparedBlock<E>, RuntimeError> {
        if base_head != self.chain.head() {
            return Err(SessionError::StalePreparedBlock.into());
        }
        self.prepare_block(request)
    }

    pub fn commit_finalised(&mut self, prepared: PreparedBlock<E>, proof: FinalityProof) -> Result<SessionHead, RuntimeError> {
        self.check_writer()?;
        if prepared.base_head() != self.chain.head() {
            return Err(SessionError::StalePreparedBlock.into());
        }
        self.admission
            .check(&AdmissionContext {
                base_head: self.chain.head(),
                transaction_count: prepared.block().ordered_cell_tx_commitments.len(),
            })
            .map_err(RuntimeError::Admission)?;
        Ok(self.chain.commit_finalised(prepared, proof)?)
    }

    /// Whether session writes are currently admitted by the host lifecycle.
    pub const fn writer_enabled(&self) -> bool {
        self.writer_enabled
    }

    pub async fn start_services(&mut self) -> Result<Vec<String>, RuntimeError> {
        let started = self.supervisor.start_all().await?;
        if let Err(error) = self.supervisor.enforce_health().await {
            self.writer_enabled = false;
            return Err(error);
        }
        self.writer_enabled = true;
        Ok(started)
    }

    pub async fn stop_services(&mut self) -> Result<Vec<String>, RuntimeError> {
        self.writer_enabled = false;
        self.supervisor.stop_all().await
    }

    pub async fn enforce_health(&mut self) -> Result<Vec<ServiceHealthReport>, RuntimeError> {
        match self.supervisor.enforce_health().await {
            Ok(reports) => Ok(reports),
            Err(error) => {
                self.writer_enabled = false;
                Err(error)
            }
        }
    }
}

/// Composition and lifecycle failures.
#[derive(Debug, thiserror::Error)]
pub enum RuntimeError {
    #[error("batch admission denied: {0}")]
    Admission(String),
    #[error(transparent)]
    Consensus(#[from] ConsensusError),
    #[error(transparent)]
    Session(#[from] SessionError),
    #[error("invalid consensus binding: {0}")]
    Binding(String),
    #[error("invalid service topology: {0}")]
    Topology(String),
    #[error("service {name} failed during {phase}: {message}")]
    Service { name: String, phase: &'static str, message: String },
    #[error("critical service {name} is not ready: {health:?}")]
    CriticalService { name: String, health: ServiceHealth },
    #[error("session writer is disabled until critical runtime services are ready")]
    WriterDisabled,
}

#[cfg(test)]
mod tests {
    use super::*;
    use myelin_consensus::{Authority, CommitteeSigner, ProofOfAuthorityConfig};
    use myelin_session::{
        ApplicationProfile, ApplicationResourceEnvelope, ApplicationVmProfile, ConsensusWal, ExecutionOutcome, FinalisedBlockRecord,
        PendingDelivery, SessionGenesis, SessionHead, StoreError,
    };
    use std::sync::Mutex;

    struct FakeService {
        name: &'static str,
        events: Arc<Mutex<Vec<String>>>,
        health: Arc<Mutex<ServiceHealth>>,
    }

    #[async_trait]
    impl ManagedService for FakeService {
        async fn start(&self) -> Result<(), ManagedServiceError> {
            self.events.lock().unwrap().push(format!("start:{}", self.name));
            *self.health.lock().unwrap() = ServiceHealth::Starting;
            Ok(())
        }

        async fn await_ready(&self) -> Result<(), ManagedServiceError> {
            self.events.lock().unwrap().push(format!("ready:{}", self.name));
            *self.health.lock().unwrap() = ServiceHealth::Ready;
            Ok(())
        }

        async fn stop(&self) -> Result<(), ManagedServiceError> {
            self.events.lock().unwrap().push(format!("stop:{}", self.name));
            *self.health.lock().unwrap() = ServiceHealth::Stopped;
            Ok(())
        }

        fn health(&self) -> ServiceHealth {
            self.health.lock().unwrap().clone()
        }
    }

    fn fake(name: &'static str, events: Arc<Mutex<Vec<String>>>) -> (Arc<FakeService>, Arc<Mutex<ServiceHealth>>) {
        let health = Arc::new(Mutex::new(ServiceHealth::Stopped));
        (Arc::new(FakeService { name, events, health: Arc::clone(&health) }), health)
    }

    fn poa_config() -> ConsensusConfig {
        let signer = CommitteeSigner::new("authority", [7; 32]).unwrap();
        ConsensusConfig::proof_of_authority(ProofOfAuthorityConfig {
            authorities: vec![Authority { id: "authority".to_owned(), public_key: signer.ckb_public_key() }],
        })
    }

    #[test]
    fn registered_adapter_exposes_one_committed_descriptor() {
        let verifier = RegisteredFinalityVerifier::new(poa_config()).unwrap();
        let descriptor = verifier.descriptor();
        assert_eq!(descriptor.consensus_kind, myelin_consensus::ConsensusKind::ProofOfAuthority);
        assert_ne!(descriptor.config_commitment, [0; 32]);
        assert_ne!(descriptor.commitment(), [0; 32]);
        assert_eq!(ConsensusBinding::from_config(poa_config()).unwrap().consensus_module_commitment, descriptor.commitment());

        let message = EncodedConsensusMessage { format_version: 3, type_tag: 9, payload: vec![1] };
        assert_eq!(consensus_message_type(&message), MessageType::new(MessageClass::Consensus, 3, 9));
    }

    #[derive(Clone, Copy, PartialEq)]
    enum AdapterBehavior {
        Valid,
        Forge,
        ChangeDuringCollection,
        ChangeDuringVerification,
    }

    struct TestEvidenceAdapter {
        descriptor: Arc<Mutex<EvidencePipelineDescriptor>>,
        fail_collect: Arc<Mutex<bool>>,
        behavior: AdapterBehavior,
    }

    #[async_trait]
    impl EvidenceAdapter for TestEvidenceAdapter {
        fn descriptor(&self) -> EvidencePipelineDescriptor {
            self.descriptor.lock().unwrap().clone()
        }

        async fn collect_evidence(
            &self,
            message: &OutboxMessage,
            stage: &EvidenceStage,
            _previous: Option<&EvidenceReceipt>,
        ) -> Result<Vec<u8>, EvidenceAdapterError> {
            if self.behavior == AdapterBehavior::ChangeDuringCollection {
                self.descriptor.lock().unwrap().stages[0].verifier_commitment = [75; 32];
            }
            if *self.fail_collect.lock().unwrap() {
                return Err(EvidenceAdapterError::new("temporary node failure"));
            }
            if self.behavior == AdapterBehavior::Forge {
                return Ok(vec![0xff]);
            }
            let mut evidence = stage.name.as_bytes().to_vec();
            evidence.extend_from_slice(&message.id);
            Ok(evidence)
        }

        fn verify_evidence(
            &self,
            message: &OutboxMessage,
            stage: &EvidenceStage,
            _previous: Option<&EvidenceReceipt>,
            evidence: &[u8],
        ) -> Result<(), EvidenceAdapterError> {
            if self.behavior == AdapterBehavior::ChangeDuringVerification {
                self.descriptor.lock().unwrap().stages[0].verifier_commitment = [75; 32];
            }
            let mut expected = stage.name.as_bytes().to_vec();
            expected.extend_from_slice(&message.id);
            if evidence != expected {
                return Err(EvidenceAdapterError::new("locally reverified evidence bytes do not match"));
            }
            Ok(())
        }
    }

    #[tokio::test]
    async fn evidence_runtime_resumes_by_stage_and_never_persists_unverified_evidence() {
        let store = Arc::new(MinimalStore::default());
        let message = OutboxMessage {
            id: [21; 32],
            consensus_module_commitment: [22; 32],
            topic: "da/test".to_owned(),
            payload: b"segment".to_vec(),
        };
        store.pending.lock().unwrap().push(PendingDelivery { height: 4, message: message.clone() });
        let descriptor = EvidencePipelineDescriptor::data_availability("da/test", [[31; 32], [32; 32]]).unwrap();
        let transient = Arc::new(Mutex::new(true));
        let adapter = Arc::new(TestEvidenceAdapter {
            descriptor: Arc::new(Mutex::new(descriptor.clone())),
            fail_collect: transient.clone(),
            behavior: AdapterBehavior::Valid,
        });
        let mut runtime = EvidenceRuntime::new(Arc::clone(&store));
        runtime.register(adapter).unwrap();
        let failed = runtime.advance_pending([7; 32], 10).await.unwrap();
        assert!(failed.advances.is_empty());
        assert_eq!(failed.failures.len(), 1);
        assert!(store.load_evidence([7; 32], message.id).unwrap().is_none());

        *transient.lock().unwrap() = false;
        let first = runtime.advance_pending([7; 32], 10).await.unwrap();
        assert_eq!(first.advances[0].accepted_stage, "payload-committed");
        assert!(!first.advances[0].complete);
        assert!(first.failures.is_empty());
        assert_eq!(store.load_evidence([7; 32], message.id).unwrap().unwrap().revision, 0);

        let mut resumed = EvidenceRuntime::new(Arc::clone(&store));
        resumed
            .register(Arc::new(TestEvidenceAdapter {
                descriptor: Arc::new(Mutex::new(descriptor.clone())),
                fail_collect: Arc::new(Mutex::new(false)),
                behavior: AdapterBehavior::Valid,
            }))
            .unwrap();
        let second = resumed.advance_pending([7; 32], 10).await.unwrap();
        assert_eq!(second.advances[0].accepted_stage, "availability-verified");
        assert!(second.advances[0].complete);
        assert!(second.failures.is_empty());
        assert!(store.pending.lock().unwrap().is_empty());
        let record = store.load_evidence([7; 32], message.id).unwrap().unwrap();
        assert_eq!(record.receipts.len(), 2);
        assert_eq!(record.revision, 1);

        let forged_message = OutboxMessage {
            id: [41; 32],
            consensus_module_commitment: [42; 32],
            topic: "court/test".to_owned(),
            payload: b"case".to_vec(),
        };
        store.pending.lock().unwrap().push(PendingDelivery { height: 5, message: forged_message.clone() });
        let forged_descriptor = EvidencePipelineDescriptor::court("court/test", [[51; 32], [52; 32], [53; 32]]).unwrap();
        let mut forged_runtime = EvidenceRuntime::new(Arc::clone(&store));
        forged_runtime
            .register(Arc::new(TestEvidenceAdapter {
                descriptor: Arc::new(Mutex::new(forged_descriptor)),
                fail_collect: Arc::new(Mutex::new(false)),
                behavior: AdapterBehavior::Forge,
            }))
            .unwrap();
        let forged = forged_runtime.advance_pending([7; 32], 10).await.unwrap();
        assert!(forged.advances.is_empty());
        assert_eq!(forged.failures.len(), 1);
        assert!(store.load_evidence([7; 32], forged_message.id).unwrap().is_none());
    }

    #[tokio::test]
    async fn evidence_runtime_rejects_descriptor_substitution_after_registration() {
        let store = Arc::new(MinimalStore::default());
        let message = OutboxMessage {
            id: [61; 32],
            consensus_module_commitment: [62; 32],
            topic: "settlement/test".to_owned(),
            payload: b"intent".to_vec(),
        };
        store.pending.lock().unwrap().push(PendingDelivery { height: 6, message: message.clone() });
        let descriptor = EvidencePipelineDescriptor::settlement("settlement/test", [[71; 32], [72; 32], [73; 32], [74; 32]]).unwrap();
        for behavior in [AdapterBehavior::Valid, AdapterBehavior::ChangeDuringCollection, AdapterBehavior::ChangeDuringVerification] {
            let mutable_descriptor = Arc::new(Mutex::new(descriptor.clone()));
            let adapter = Arc::new(TestEvidenceAdapter {
                descriptor: Arc::clone(&mutable_descriptor),
                fail_collect: Arc::new(Mutex::new(behavior == AdapterBehavior::ChangeDuringCollection)),
                behavior,
            });
            let mut runtime = EvidenceRuntime::new(Arc::clone(&store));
            runtime.register(adapter).unwrap();
            if behavior == AdapterBehavior::Valid {
                mutable_descriptor.lock().unwrap().stages[0].verifier_commitment = [75; 32];
            }
            let result = runtime.advance_pending([7; 32], 10).await;
            assert!(matches!(result, Err(EvidenceRuntimeError::Registration(message)) if message.contains("changed")));
            assert!(store.load_evidence([7; 32], message.id).unwrap().is_none());
            assert_eq!(store.pending.lock().unwrap().len(), 1);
        }
    }

    #[tokio::test]
    async fn evidence_scan_reaches_the_second_topic_and_retries_the_first() {
        for (limit, register_first) in [(1, false), (1, true), (2, true)] {
            let session = [7; 32];
            let store = Arc::new(MinimalStore::default());
            let mut runtime = EvidenceRuntime::new(store.clone());
            let offline = Arc::new(Mutex::new(true));
            for (n, topic) in [(1, "da/first"), (2, "da/second")] {
                let message =
                    OutboxMessage { id: [n; 32], consensus_module_commitment: [82; 32], topic: topic.into(), payload: vec![n] };
                store.pending.lock().unwrap().push(PendingDelivery { height: 7, message });
                if n == 2 || register_first {
                    runtime
                        .register(Arc::new(TestEvidenceAdapter {
                            descriptor: Arc::new(Mutex::new(
                                EvidencePipelineDescriptor::data_availability(topic, [[91; 32], [92; 32]]).unwrap(),
                            )),
                            fail_collect: if n == 1 { offline.clone() } else { Arc::new(Mutex::new(false)) },
                            behavior: AdapterBehavior::Valid,
                        }))
                        .unwrap();
                }
            }
            for stage in 0..2 {
                let first = runtime.advance_pending(session, limit).await.unwrap();
                assert_eq!(first.scanned, limit);
                assert_eq!(first.failures.len(), usize::from(register_first));
                if register_first {
                    assert_eq!(first.failures[0].message_id, [1; 32]);
                    assert!(matches!(first.failures[0].error, EvidenceFailureKind::Adapter(_)));
                }
                let batch = if limit == 1 {
                    assert!(first.advances.is_empty());
                    assert_eq!(runtime.advance_pending(session, 0).await.unwrap(), EvidenceBatch::default());
                    runtime.advance_pending(session, limit).await.unwrap()
                } else {
                    first
                };
                assert_eq!(batch.advances.len(), 1);
                assert_eq!(batch.advances[0].message_id, [2; 32]);
                assert_eq!(batch.advances[0].revision, stage);
                assert_eq!(batch.advances[0].complete, stage == 1);
                assert!(store.load_evidence(session, [1; 32]).unwrap().is_none());
            }
            assert!(store.load_evidence(session, [2; 32]).unwrap().unwrap().is_complete());
            assert_eq!(store.pending.lock().unwrap().len(), 1);
            if register_first {
                *offline.lock().unwrap() = false;
                let retry = runtime.advance_pending(session, limit).await.unwrap();
                assert_eq!(retry.advances[0].message_id, [1; 32]);
                assert!(!retry.advances[0].complete);
            }
        }
    }

    #[tokio::test]
    async fn supervisor_starts_topologically_and_stops_in_reverse() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let (store, _) = fake("store", Arc::clone(&events));
        let (network, _) = fake("network", Arc::clone(&events));
        let (driver, _) = fake("driver", Arc::clone(&events));
        let mut supervisor = ServiceSupervisor::new(Duration::from_secs(1)).unwrap();
        supervisor.register("driver", vec!["network".to_owned()], ServiceCriticality::Critical, driver).unwrap();
        supervisor.register("store", vec![], ServiceCriticality::Critical, store).unwrap();
        supervisor.register("network", vec!["store".to_owned()], ServiceCriticality::Restartable, network).unwrap();

        assert_eq!(supervisor.start_all().await.unwrap(), vec!["store", "network", "driver"]);
        assert_eq!(supervisor.stop_all().await.unwrap(), vec!["driver", "network", "store"]);
        assert_eq!(
            *events.lock().unwrap(),
            vec![
                "start:store",
                "ready:store",
                "start:network",
                "ready:network",
                "start:driver",
                "ready:driver",
                "stop:driver",
                "stop:network",
                "stop:store",
            ]
        );
    }

    #[tokio::test]
    async fn critical_health_failure_stops_every_started_service() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let (store, store_health) = fake("store", Arc::clone(&events));
        let (metrics, _) = fake("metrics", Arc::clone(&events));
        let mut supervisor = ServiceSupervisor::new(Duration::from_secs(1)).unwrap();
        supervisor.register("store", vec![], ServiceCriticality::Critical, store).unwrap();
        supervisor.register("metrics", vec!["store".to_owned()], ServiceCriticality::Optional, metrics).unwrap();
        supervisor.start_all().await.unwrap();
        *store_health.lock().unwrap() = ServiceHealth::Failed("disk".to_owned());
        assert!(matches!(supervisor.enforce_health().await, Err(RuntimeError::CriticalService { .. })));
        let events = events.lock().unwrap();
        assert!(events.ends_with(&["stop:metrics".to_owned(), "stop:store".to_owned()]));
    }

    #[test]
    fn topology_rejects_unknown_dependencies_and_cycles() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let (a, _) = fake("a", Arc::clone(&events));
        let (b, _) = fake("b", events);
        let mut unknown = ServiceSupervisor::new(Duration::from_secs(1)).unwrap();
        unknown.register("a", vec!["missing".to_owned()], ServiceCriticality::Critical, a).unwrap();
        assert!(matches!(unknown.topological_order(), Err(RuntimeError::Topology(_))));

        let mut cycle = ServiceSupervisor::new(Duration::from_secs(1)).unwrap();
        cycle.register("a", vec!["b".to_owned()], ServiceCriticality::Critical, b.clone()).unwrap();
        cycle.register("b", vec!["a".to_owned()], ServiceCriticality::Critical, b).unwrap();
        assert!(matches!(cycle.topological_order(), Err(RuntimeError::Topology(_))));
    }

    struct PanicOnStart;

    #[async_trait]
    impl ManagedService for PanicOnStart {
        async fn start(&self) -> Result<(), ManagedServiceError> {
            panic!("contained service panic")
        }

        async fn await_ready(&self) -> Result<(), ManagedServiceError> {
            Ok(())
        }

        async fn stop(&self) -> Result<(), ManagedServiceError> {
            Ok(())
        }

        fn health(&self) -> ServiceHealth {
            ServiceHealth::Failed("panic".to_owned())
        }
    }

    struct HungOnStart;

    #[async_trait]
    impl ManagedService for HungOnStart {
        async fn start(&self) -> Result<(), ManagedServiceError> {
            std::future::pending().await
        }

        async fn await_ready(&self) -> Result<(), ManagedServiceError> {
            Ok(())
        }

        async fn stop(&self) -> Result<(), ManagedServiceError> {
            Ok(())
        }

        fn health(&self) -> ServiceHealth {
            ServiceHealth::Starting
        }
    }

    #[tokio::test]
    async fn supervisor_contains_panics_and_bounds_hung_services() {
        let mut panicking = ServiceSupervisor::new(Duration::from_millis(20)).unwrap();
        panicking.register("panic", vec![], ServiceCriticality::Critical, Arc::new(PanicOnStart)).unwrap();
        assert!(matches!(panicking.start_all().await, Err(RuntimeError::Service { phase: "start", .. })));

        let mut hung = ServiceSupervisor::new(Duration::from_millis(20)).unwrap();
        hung.register("hung", vec![], ServiceCriticality::Critical, Arc::new(HungOnStart)).unwrap();
        assert!(matches!(hung.start_all().await, Err(RuntimeError::Service { phase: "start", .. })));
    }

    struct FailsOnStart;

    #[async_trait]
    impl ManagedService for FailsOnStart {
        async fn start(&self) -> Result<(), ManagedServiceError> {
            Err(ManagedServiceError::new("optional service unavailable"))
        }

        async fn await_ready(&self) -> Result<(), ManagedServiceError> {
            Ok(())
        }

        async fn stop(&self) -> Result<(), ManagedServiceError> {
            Ok(())
        }

        fn health(&self) -> ServiceHealth {
            ServiceHealth::Failed("unavailable".to_owned())
        }
    }

    #[tokio::test]
    async fn optional_start_failure_does_not_stop_an_independent_critical_service() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let (writer, _) = fake("writer", events);
        let mut supervisor = ServiceSupervisor::new(Duration::from_secs(1)).unwrap();
        supervisor.register("metrics", vec![], ServiceCriticality::Optional, Arc::new(FailsOnStart)).unwrap();
        supervisor.register("writer", vec![], ServiceCriticality::Critical, writer).unwrap();

        assert_eq!(supervisor.start_all().await.unwrap(), vec!["writer"]);
        let reports = supervisor.enforce_health().await.unwrap();
        assert!(reports.iter().any(|report| {
            report.name == "metrics"
                && report.criticality == ServiceCriticality::Optional
                && matches!(report.health, ServiceHealth::Failed(_))
        }));
        assert!(reports.iter().any(|report| report.name == "writer" && report.health == ServiceHealth::Ready));
    }

    #[derive(Clone)]
    struct RootExecutor(Hash32);

    impl TransitionExecutor for RootExecutor {
        fn state_root(&self) -> Hash32 {
            self.0
        }

        fn execute_block(
            &mut self,
            _height: u64,
            _frame_input: &myelin_session::FrameInput,
            _consumed_handoffs: &[myelin_session::SessionHandoff],
            _transactions: &[Vec<u8>],
        ) -> std::result::Result<ExecutionOutcome, String> {
            Ok(ExecutionOutcome { ordered_cell_tx_commitments: vec![], data_commitments: vec![], outbox: vec![], cycles: 0 })
        }

        fn snapshot(&self) -> std::result::Result<Vec<u8>, String> {
            Ok(self.0.to_vec())
        }
    }

    #[derive(Default)]
    struct MinimalStore {
        genesis: Mutex<Option<SessionGenesis>>,
        head: Mutex<Option<SessionHead>>,
        pending: Mutex<Vec<PendingDelivery>>,
        evidence: Mutex<HashMap<Hash32, EvidenceRecord>>,
    }

    impl SessionStore for MinimalStore {
        fn create_session(&self, genesis: &SessionGenesis, head: &SessionHead) -> std::result::Result<(), StoreError> {
            *self.genesis.lock().unwrap() = Some(genesis.clone());
            *self.head.lock().unwrap() = Some(head.clone());
            Ok(())
        }

        fn load_genesis(&self, _session_id: Hash32) -> std::result::Result<SessionGenesis, StoreError> {
            self.genesis.lock().unwrap().clone().ok_or_else(|| StoreError::NotFound("genesis".to_owned()))
        }

        fn load_head(&self, _session_id: Hash32) -> std::result::Result<SessionHead, StoreError> {
            self.head.lock().unwrap().clone().ok_or_else(|| StoreError::NotFound("head".to_owned()))
        }

        fn load_chain_page(&self, _: Hash32, _: u64, _: usize) -> std::result::Result<Vec<FinalisedBlockRecord>, StoreError> {
            Ok(vec![])
        }

        fn load_command_receipt(
            &self,
            _: Hash32,
            _: Hash32,
        ) -> std::result::Result<Option<myelin_session::CommandReceipt>, StoreError> {
            Ok(None)
        }

        fn load_checkpoint(&self, id: Hash32) -> std::result::Result<myelin_session::StateCheckpoint, StoreError> {
            let genesis = self.load_genesis(id)?;
            Ok(myelin_session::StateCheckpoint {
                session_id: id,
                finalised_height: None,
                state_root: genesis.config.initial_state_root,
                state_snapshot: genesis.state_snapshot,
            })
        }

        fn load_checkpoint_before(&self, id: Hash32, _: u64) -> std::result::Result<myelin_session::StateCheckpoint, StoreError> {
            self.load_checkpoint(id)
        }

        fn commit_block(
            &self,
            _expected_head: &SessionHead,
            _new_head: &SessionHead,
            _record: &FinalisedBlockRecord,
        ) -> std::result::Result<(), StoreError> {
            Ok(())
        }

        fn load_consensus_wal(&self, _session_id: Hash32) -> std::result::Result<Option<ConsensusWal>, StoreError> {
            Ok(None)
        }

        fn compare_and_set_consensus_wal(
            &self,
            _expected_revision: Option<u64>,
            _wal: &ConsensusWal,
        ) -> std::result::Result<(), StoreError> {
            Ok(())
        }

        fn pending_outbox_page(
            &self,
            _: Hash32,
            cursor: Option<OutboxCursor>,
            limit: usize,
        ) -> Result<myelin_session::OutboxPage, StoreError> {
            let pending = self.pending.lock().unwrap();
            let through_height = cursor.map_or_else(|| pending.last().map_or(0, |d| d.height), |c| c.through_height);
            let deliveries: Vec<_> = pending
                .iter()
                .filter(|d| d.height <= through_height && cursor.is_none_or(|c| (d.height, d.message.id) > c.after))
                .take(limit)
                .cloned()
                .collect();
            let next = deliveries
                .last()
                .filter(|_| deliveries.len() == limit)
                .map(|last| OutboxCursor { after: (last.height, last.message.id), through_height });
            Ok(myelin_session::OutboxPage { deliveries, next })
        }

        fn acknowledge_outbox(&self, _session_id: Hash32, message_id: Hash32) -> std::result::Result<(), StoreError> {
            let mut pending = self.pending.lock().unwrap();
            if let Some(index) = pending.iter().position(|delivery| delivery.message.id == message_id) {
                pending.remove(index);
            }
            Ok(())
        }

        fn load_evidence(&self, _session_id: Hash32, message_id: Hash32) -> std::result::Result<Option<EvidenceRecord>, StoreError> {
            Ok(self.evidence.lock().unwrap().get(&message_id).cloned())
        }

        fn compare_and_set_evidence(
            &self,
            expected_revision: Option<u64>,
            record: &EvidenceRecord,
        ) -> std::result::Result<(), StoreError> {
            let mut evidence = self.evidence.lock().unwrap();
            if evidence.get(&record.message_id).map(|value| value.revision) != expected_revision {
                return Err(StoreError::Conflict("evidence revision changed".to_owned()));
            }
            evidence.insert(record.message_id, record.clone());
            Ok(())
        }
    }

    #[tokio::test]
    async fn runtime_host_gates_writes_on_critical_service_health() {
        let consensus_config = poa_config();
        let binding = ConsensusBinding::from_config(consensus_config.clone()).unwrap();
        let session_config = SessionConfig {
            session_id: [2; 32],
            consensus_kind: binding.consensus_kind,
            consensus_config_commitment: binding.consensus_config_commitment,
            consensus_module_commitment: binding.consensus_module_commitment,
            consensus_wal_schema_hash: binding.consensus_wal_schema_hash,
            application_profile: ApplicationProfile {
                command_identity_required: false,
                application_id: "runtime-host-test".to_owned(),
                program_digest: [11; 32],
                input_schema_hash: [12; 32],
                state_codec_hash: [13; 32],
                logical_time_policy_hash: [14; 32],
                entropy_policy_hash: [15; 32],
                vm: ApplicationVmProfile { spawn_ipc_required: false },
                resources: ApplicationResourceEnvelope {
                    max_frame_inputs: 1,
                    max_frame_input_bytes: 1,
                    max_frame_cycles: 1,
                    max_logical_time_span: 1,
                    max_inspect_query_bytes: 1,
                    max_inspect_result_bytes: 1,
                },
                court_profile_hash: [16; 32],
                handoff_policy_hash: [17; 32],
            },
            initial_state_root: [1; 32],
            initial_input_position: 0,
            initial_logical_time: 0,
            initial_timestamp_ms: 0,
            predecessor: None,
            max_block_transactions: 1,
            max_block_bytes: 1,
            max_future_drift_ms: 1,
            commit_limits: myelin_session::CommitResourceLimits::default(),
            protocol_effects: myelin_session::ProtocolEffectsPolicy::Disabled,
        };
        let events = Arc::new(Mutex::new(Vec::new()));
        let (writer, writer_health) = fake("writer", events);
        let mut supervisor = ServiceSupervisor::new(Duration::from_secs(1)).unwrap();
        supervisor.register("writer", vec![], ServiceCriticality::Critical, writer).unwrap();
        let mut host = RuntimeHost::create(
            session_config,
            consensus_config,
            RootExecutor([1; 32]),
            Arc::new(MinimalStore::default()),
            supervisor,
            Arc::new(UnrestrictedAdmission),
        )
        .unwrap();

        assert!(matches!(host.check_writer(), Err(RuntimeError::WriterDisabled)));
        host.start_services().await.unwrap();
        assert!(host.writer_enabled());
        host.check_writer().unwrap();

        *writer_health.lock().unwrap() = ServiceHealth::Failed("writer stopped".to_owned());
        assert!(matches!(host.check_writer(), Err(RuntimeError::CriticalService { .. })));
        assert!(!host.writer_enabled());
        assert!(matches!(host.enforce_health().await, Err(RuntimeError::CriticalService { .. })));
        assert!(!host.writer_enabled());
        assert!(matches!(host.check_writer(), Err(RuntimeError::WriterDisabled)));
    }
}
