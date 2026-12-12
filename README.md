<div align="center">

<h1>Myelin</h1>

[![CKB Pulse](https://pulse-lab.lusocryptolabs.com/badge/repo.svg?name=Myelin-Labs%2FMyelin)](https://pulse-lab.lusocryptolabs.com/?repo=Myelin-Labs%2FMyelin)

<p><strong>An evidence-bound finite-Cell session runtime for CKB</strong></p>

<p>Execute typed Cell transitions off-chain, schedule independent work in parallel, verify every script group in CKB-VM, and produce evidence that can be checked against CKB.</p>

<p><a href="#quick-start">Quick start</a> · <a href="docs/MYELIN_ARCHITECTURE.md">Architecture</a> · <a href="CHANGELOG.md">Changelog</a></p>

</div>

Myelin is **in production** as a CKB-aligned session runtime. Its operating model combines deterministic execution, closed-validator finality, durable recovery, and evidence-bound CKB integration. See the [session safety contracts](docs/architecture/session-safety.md) for application and operator responsibilities.

## Why Myelin?

CKB already gives applications deterministic Cell transitions and script verification. A long-running off-chain session needs another layer: it must order many transitions, run independent work concurrently, preserve an auditable state lineage, and carry a disputed result back toward L1.

| CKB primitive | Session-level problem | What Myelin adds |
| --- | --- | --- |
| One transaction consumes and creates Cells | A session contains many dependent transitions | Finite `CellTx` blocks with exact pre/post state roots |
| An OutPoint can be consumed only once | Different Cells may still represent one logical object | State-resolved logical conflict keys |
| Lock and type script groups run in CKB-VM | Independent transactions should not all be serialized | CellDAG scheduling with READ/WRITE awareness |
| A node accepts and commits a transaction | Off-chain claims need inspectable provenance | A monotonic CKB evidence receipt chain |

## Architecture at a glance

```mermaid
flowchart TB
    subgraph BUILD["1. Compile"]
        direction LR
        CS["Application source or prebuilt program"] --> CA["Artifact producer"] --> TX["CellTx + access template"]
    end

    subgraph PRODUCE["2. Reserve one candidate"]
        direction LR
        P["Instant / Interval / Open / Never"] --> B["Bounded ordered batch"]
    end

    subgraph EXECUTE["3. Resolve and execute"]
        direction LR
        R["Resolve live Cells + conflict keys"] --> D["CellDAG + mempool"] --> VM["CKB-VM script groups"]
    end

    subgraph COMMIT["4. Finalise and commit"]
        direction LR
        ST["Atomic state transition"] --> CO["Genesis-bound finality"] --> AC["Block + latest checkpoint<br/>+ head + outbox"]
    end

    subgraph PROVE["5. Prove against CKB"]
        direction LR
        EV["Projection + DA + court<br/>+ settlement evidence"] --> AD["CKB evidence adapter"] --> CKB["Authoritative CKB node"]
    end

    TX --> P
    B --> R
    VM --> ST
    AC --> EV
```

Four rules keep the modules from trusting data outside their remit:

- **Applications describe access; Myelin resolves identity.** Compiler metadata is an access template, never a trusted final conflict key.
- **CellDAG schedules transactions; CKB-VM verifies scripts.** Scheduling is outside the VM and does not change script semantics.
- **Consensus finalizes a session result; it does not make execution valid.** VM verification and state transition are consensus-independent.
- **Evidence stages are earned from receipts.** A caller cannot promote a projection with a boolean flag.

### Continuous service modules

The reusable continuous-session path is split into twelve optional workspace crates:

| Crate | Boundary |
| --- | --- |
| `myelin-session` | Genesis-bound application profiles, execution frames, read-only inspection, bounded range replay, continuous heads, successor sealing, single-use handoffs, exact finality binding, and transactional outbox |
| `myelin-session-producer` | Strictly configurable `Instant`, `Interval`, lazy `Open`, `Never`, and manual production; bounded reserving batches; reusable host scheduling; and a single-writer hand-off to finality and atomic commit |
| `myelin-session-journal` | Durable original commands, authenticated identities, bounded reconstruction, exact signed submission bindings, canonical result recovery and later-epoch absence reconciliation; original identities survive retries |
| `myelin-session-authority` | Explicit single-authority PoA gateway with durable ownership epochs, canonical-head watermark, signed command observations, mTLS service/client and certified idempotent effects |
| `myelin-session-bundle` | Bounded content-addressed export, independent genesis/profile/artifact trust, causal dependency checks, finality audit and Linux isolated replay; typed file packages carry complete reference source/vendor/toolchain inputs for offline reproduction |
| `myelin-session-store-rocksdb` | Versioned RocksDB schema, synchronous WAL, atomic block/checkpoint/head/outbox/successor/handoff CAS, receipt-stage persistence, and durable per-peer network queues |
| `myelin-session-network` | Recipient-bound Schnorr envelopes, closed-peer authorization, replay/equivocation checks, mTLS gRPC transport, and ACK-after-durability delivery |
| `myelin-session-worker` | Opt-in Linux process execution with pinned artifacts, CPU/address-space/wall-time limits, cancellation, bounded transport and separate host metrics |
| `myelin-session-transfer` | Owner-authorized scarce transfers and copyable receipts in one store, with canonical payloads and replay; authoritative cancellation, later refunds, consumed-lock retirement and exact-successor inheritance |
| `myelin-session-runtime` | Embeddable composition root, locally verified crash-resumable evidence pipelines, dependency-ordered lifecycle supervision, health enforcement, and the session writer gate |
| `myelin-session-escrow` | Optional finalized-CKB funding attachment, conserved balances, expiry/debit constraints, pluggable typed assets, evidence-bound exit construction, and finalized-settlement verification |
| `myelin-wallet-auth` | Standard CKB Blake160 identity derivation, CKB-personalized login/PoA digests, and compact recoverable secp256k1 signatures |

These crates are adapters, not a daemon that silently changes Myelin's scope. An application may embed a one-process PoA driver or connect an external coordinator through the finality and network interfaces. PoA, static committee, and Tendermint here are closed-validator session engines; none makes Myelin a permissionless chain.

The optional [native command adapter](docs/architecture/command-applications.md)
includes standalone inventory/save and two-player turn examples. They share
profile, journal, query, receipt and crash-recovery contracts while keeping game
rules outside the session core. Their capability manifests distinguish native
host replay from CKB-VM, settlement and tick-tape support.

### Session safety

In [Myelin 0.32.0](docs/releases/myelin-0.32.0.md), evidence workers rotate
through a bounded queue. A failed provider leaves its message pending while
other topics can advance. Acknowledgements survive restarts and concurrent
delivery. **Use a fresh directory for RocksDB schema 17** and retain previous
stores with their original verification executables.

Applications can require stable command identities in the genesis profile.
Command receipts are committed atomically with blocks and recoverable through
`SessionChain::command_status`; reconstructed transactions cannot reuse a
committed identity. Producer candidates carry their construction head and
ambiguous commit outcomes retain reservations for reconciliation.

`RuntimeHost` requires an explicit admission policy and exposes guarded prepare
and commit methods. `RecoverabilityAdmission` bounds advancement beyond a
canonical independently recoverable checkpoint and re-verifies supplied evidence
before execution and commit. It is a local operational control, not a deployed
DA provider or a new consensus proof. Escrow integrations must explicitly supply
an application binding verifier. See [integration contracts](docs/architecture/session-safety.md).

### Continuous operation

An application may queue completed epochs in its own journal up to a configured
backlog cap. `myelin-session-producer` reserves one bounded batch from the
current durable head and sends one candidate through execution, proof
verification, and atomic commit. It does not prepare a descendant candidate
while the first is in flight. After the durable head advances, the producer
asks the transaction source to acknowledge the reservation; a failed commit or
orderly shutdown releases it.

```mermaid
flowchart LR
    J["Application journal"] --> P["Reserve one bounded batch"]
    P --> E["Execute + verify exact proof"]
    E --> C["Atomic block · latest checkpoint<br/>· head · outbox"]
    C --> A["Acknowledge source reservation"]
```

`Instant`, `Interval`, lazy `Open`, and `Never` with manual production control
when a batch closes. They do not decide VM validity or create finality. On
restart, Myelin audits the finalised block-and-proof chain, restores the latest
checkpoint, checks its root against the durable head, and opens the writer only
after those checks pass. A bounded range replay starts from genesis or an
explicit caller-trusted anchor before the requested range, reexecutes every intervening frame, and
emits a receipt binding the profile, inputs, roots, transaction bytes, and
resource totals.

## Quick start

The repository pins its Rust toolchain and tracks `Cargo.lock`.

### 1. Check the workspace

```bash
scripts/myelin_production_gate.sh --profile core --out target/validation
```

### 2. Run a complete local session

```bash
cargo run --locked -p myelin-cli -- session open-fixture \
  --consensus static-closed-committee \
  --out /tmp/myelin-open.json

cargo run --locked -p myelin-cli -- session commit-fixture \
  --session /tmp/myelin-open.json \
  --out /tmp/myelin-commit.json

cargo run --locked -p myelin-cli -- session court-bundle \
  --commit /tmp/myelin-commit.json \
  --chunk-index 0 \
  --out /tmp/myelin-court.json

cargo run --locked -p myelin-cli -- session verify-court-bundle \
  --bundle /tmp/myelin-court.json \
  --out /tmp/myelin-court-verification.json
```

This produces an opened session, a finalized session block, one disputed-chunk input shape, and a verification report. Continue with the [first-run walkthrough](docs/getting-started/first-run.md) for DA and settlement steps, or inspect every command with:

```bash
cargo run --locked -p myelin-cli -- --help
```

## The execution model

### Cells move through an atomic state transition

Myelin consumes live input Cells and creates output Cells. A transition is applied only after every required script group succeeds against the exact resolved context:

```text
S(n+1) = Apply(S(n), verified CellTx)

required pre-state root  = root(S(n))
committed post-state root = root(S(n+1))
```

If verification fails, the state stays at `S(n)`.

### Transaction identity separates raw data from witnesses

```text
Myelin CellTx txid = BLAKE3(txid domain || raw transaction fields)
Myelin CellTx wtxid = BLAKE3(wtxid domain || raw fields || witnesses)
Projected CKB hash  = CKB_BLAKE2b(Molecule(raw CKB transaction))
```

Changing a witness changes `wtxid`, but not the raw transaction identity. The projection report records the distinct CKB wire hash instead of pretending the Myelin-native hash is a CKB hash.

### Every CKB script group gets its own VM

For one transaction, Myelin resolves full input Cells, constructs lock and type groups by complete script hash, loads code or dep-group members from `cell_deps`, and executes each group in an independent CKB-VM instance. All groups share one transaction-level cycle budget, and the transaction succeeds only when every group exits with code `0`.

## Conflict scheduling and parallelism

Myelin handles two different hazards:

1. **Physical conflict:** two transactions consume the same `OutPoint`. They are competing spends, so both cannot be admitted.
2. **Logical conflict:** different Cells refer to the same session, pool, order, or other application object. They must be ordered when either access writes.

The logical identity is derived from authenticated Cell state:

```text
conflict_hash = BLAKE3(
  "myelin-typed-cell/conflict-hash"
  || full type-script identity
  || canonical conflict-key value
)
```

| Same `conflict_hash` | Scheduler result |
| --- | --- |
| READ + READ | Run in parallel |
| READ + WRITE | Add an ordering edge |
| WRITE + WRITE | Add an ordering edge, or let admission/RBF keep one package |

```mermaid
flowchart TD
    A["Two candidate transactions"] --> B{"Same input OutPoint?"}
    B -- "yes" --> X["Reject the competing spend"]
    B -- "no" --> C{"Same logical conflict hash?"}
    C -- "no" --> P["Parallel candidates"]
    C -- "yes" --> D{"Both READ?"}
    D -- "yes" --> P
    D -- "no" --> O["Deterministic ordering edge"]
```

When all session state lives in one consumed Cell, the OutPoint rule already serializes writers. Logical conflict keys become important when one object is sharded across Cells or when receipt Cells read and update the same session.

## CKB evidence, not projection-by-assertion

The CKB adapter advances only when the receipt for the next stage can be recomputed and verified:

```mermaid
flowchart TB
    subgraph VERIFY["Projection and verification"]
        direction LR
        W["Wire encoded"] --> R["Context resolved"] --> V["Consensus validated"] --> S["Scripts verified"]
    end

    subgraph CHAIN["Node and chain evidence"]
        direction LR
        N["Node accepted"] --> C["Committed"] --> F["Finalized by depth"]
    end

    S --> N
    F -. "future" .-> P["Public-testnet court verdict"]
```

| Stage | Required evidence |
| --- | --- |
| Wire encoded | Canonical CKB Molecule transaction bytes and raw hash |
| Context resolved | Inputs, code deps, dep-group members, headers, stable tip, chain and consensus identity |
| Consensus validated | Successful authoritative-node `test_tx_pool_accept` receipt |
| Scripts verified | Strict local CKB-VM execution over that exact resolved context |
| Node accepted | Exact-hash submission and observable pool/chain status |
| Committed | Canonical block identity and locally verified CKB transaction Merkle proof |
| Finalized by depth | Canonical re-query, configured confirmations, and reorganization checks |

The pure `project_cell_tx_to_ckb` function is defined to stop at **wire encoded**. Higher claims exist only in `CkbEvidenceProjection` and its linked receipts. Confirmation depth is operational finality evidence, not a claim of absolute CKB irreversibility.

## Language-independent contract artifacts

Myelin consumes compiled programs, transactions and application metadata. It does not
require a source language or compiler. The [artifact contract](docs/architecture/contract-artifacts.md)
binds the exact ELF to its SHA-256, CKB Data2 code hash, execution profile, entry,
witness ABI, deployment dependencies and build provenance. Live carrier submission
accepts `--verifier-artifact`; source files are optional provenance.

The optional [CellScript integration](integrations/cellscript/README.md) has its own
Cargo workspace, lock, compiler reproduction and carrier acceptance commands. It
is excluded from root builds and validation profiles. It produces the same generic
artifact format using the existing upstream `ckb` profile.

## Current capabilities and limits

| Capability | Current status |
| --- | --- |
| Typed Cell execution, state-resolved conflicts, atomic state roots | Supported and validated |
| Strict local CKB-VM verification with a shared transaction cycle budget | Supported and validated |
| Static committee, rotating PoA, and full-round Tendermint closed-validator finality | Supported and validated |
| Language-specific compiler reproduction | Optional integration workspace |
| Live CKB admission, commitment, transaction proof, depth, and reorg checks | Exercised on parent devnet and public testnet |
| Standard-lock transaction admission and commitment on public CKB testnet | Exercised with finalized evidence |
| Canonical CKB `secp256k1_blake160_multisig_all` construction and verification | Public-testnet 2-of-3 create/spend exercised |
| Full disputed-chunk court and economics | Separate application protocol and deployment work |
| Provider-neutral DA certificate core | Available; external provider/auditor integrations remain separate work |
| Public-testnet deployment | Partial: standard/multisig locks only; verifier/court/DA pending |
| Validator participation | Closed validator or authority set bound at session genesis |

The deployment roadmap covers public-testnet verifier/court deployment, full court adjudication and economics, independent DA provider/auditor integrations, broader differential/fuzz/soak coverage, safe multi-parent overlays, and operator key procedures. The [archived public-testnet evidence](evidence/ckb-testnet/2026-07-29-multisig/README.md) covers standard and canonical multisig lock paths. Network-specific court, DA, and custody guarantees require their own deployment evidence. The DA certificate model is documented in [the DA design](docs/MYELIN_DA_DESIGN.md). See the [0.32.0 release record](docs/releases/myelin-0.32.0.md) for changes and compatibility requirements.

## Validation

Run local workspace and process validation:

```bash
scripts/myelin_production_gate.sh --profile core --out target/validation
```

Select `--profile ckb` for the core plus strict Rust microgame CKB devnet acceptance,
or choose independent lanes with `--lane`. Each selected lane is required; missing tools
fail that profile. The default core profile explicitly skips external integrations.
Reports bind the exact working tree, commands, logs and artifacts. See
[validation profiles and CI](docs/operations/production-gate.md).

## Repository guide

| Path | Start here when you want to… |
| --- | --- |
| [`exec/`](exec) | inspect `CellTx`, CellDAG, CKB-VM execution, or projection reports |
| [`state/`](state) | inspect live Cell state, atomic transitions, conflict resolution, or DA primitives |
| [`mempool/`](mempool) | inspect admission, fee/conflict scoring, or atomic RBF |
| [`consensus/`](consensus) | inspect closed-validator signatures and finality |
| [`session/`](session) | inspect canonical session blocks, durable heads, finality verification, and recovery audit |
| [`session-producer/`](session-producer) | inspect production policies, reservations, batch caps, and the single-writer hand-off |
| [`session-worker/`](session-worker) | run trusted native executors in terminable, resource-limited processes |
| [`session-runtime/`](session-runtime) | inspect component wiring, lifecycle supervision, health checks, and the writer gate |
| [`session-store-rocksdb/`](session-store-rocksdb) | inspect atomic block/checkpoint/head/outbox persistence, WAL, and durable queues |
| [`session-network/`](session-network) | inspect authenticated module-neutral envelopes and replay/equivocation checks |
| [`session-escrow/`](session-escrow) | inspect optional funded-session accounting and evidence-bound exit construction |
| [`wallet-auth/`](wallet-auth) | inspect CKB wallet identity and login/PoA signature helpers |
| [`ckb-adapter/`](ckb-adapter) | produce or verify authoritative CKB evidence receipts |
| [`integrations/cellscript/`](integrations/cellscript) | optional independently locked compiler integration |
| [`cli/`](cli) | run session, court, DA, settlement, and CKB evidence workflows |

## Documentation

| Question | Document |
| --- | --- |
| How do I run the whole local flow? | [First-run walkthrough](docs/getting-started/first-run.md) |
| What is the complete data and control model? | [Architecture](docs/MYELIN_ARCHITECTURE.md) |
| How does continuous production and recovery work? | [Session lifecycle](docs/interactions/session-flow.md) |
| How does the independent Veloren research fork integrate? | [Veloren integration](docs/integrations/veloren-research-fork.md) |
| Where does Myelin differ from CKB? | [Semantic deviations](MYELIN_CKB_SEMANTIC_DEVIATIONS.md) |
| How are evidence stages verified? | [CKB projection audit](MYELIN_CKB_PROJECTION_AUDIT.md) |
| How does the compiler boundary work? | [Contract artifacts](docs/architecture/contract-artifacts.md) |
| How do I use every CLI command? | [CLI reference](docs/operations/cli.md) |
| What does the merge-readiness gate run? | [Production gate](docs/operations/production-gate.md) |
| What changed in v0.32.0? | [Release record](docs/releases/myelin-0.32.0.md) |

## License

MIT. See [LICENSE](LICENSE).
