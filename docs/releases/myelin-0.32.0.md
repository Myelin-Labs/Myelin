# Myelin 0.32.0

Myelin 0.32.0 lets a session keep processing evidence when one provider is
offline. It also adds resumable recovery, portable replay bundles and
transfers between independently operated stores. These features apply to
controlled sessions with explicit validator and authority policies.

**Start new sessions in a fresh data directory.** Keep existing stores,
exports and verification executables together. This release rejects older
store formats and provides no in-place upgrade.

## Evidence delivery

- A bounded scan rotates across topics in height and message ID order. Even
  with a one-message limit, a failing or unregistered first topic gives the
  next message a turn. New blocks enter the next pass.
- Registration fixes every stage and verifier. Each successful attempt
  appends one locally verified receipt to the existing chain. Configuration
  changes and corrupt records stop the scan.
- Acknowledgements survive concurrent delivery and restart. A known message
  can be acknowledged again. Unknown IDs, damaged indexes and incomplete
  receipt chains still fail.

## Recovery and transfers

- Command journals reconcile uncertain commits. Writer fencing, aggregate
  resource limits and explicit successor policies protect session continuity.
- Range replay starts at genesis unless the caller supplies a trusted anchor.
  Warm-up consumes the replay budget. Archive bundles retain the dependencies
  needed to check historical results offline.
- Shared-store transfers coordinate consumption and cancellation. Independent
  stores verify source proofs before intake. Transfers of scarce test assets
  also require a configured authority to certify the terminal outcome.

## CKB and compiler integration

The microgame reference checks a disputed game result with a RISC-V script
on an isolated CKB devnet using test assets. Public-network deployment,
independent data availability and production custody require separate evidence.

The optional CellScript adapter now lives in its own Cargo workspace under
`integrations/cellscript`. Myelin accepts a generic contract artifact. The
external CellScript compiler remains pinned to its own v0.31.0 release.

## Upgrading applications

| Component | Required change |
| --- | --- |
| Storage | Use RocksDB schema 17, MREC 14, session block 6, journal 2 and bundle 3. Preserve earlier data with its matching runtime. |
| Evidence workers | Read `EvidenceBatch.scanned`, `advances` and `failures` from `advance_pending`. An empty list of advances can still mean queued work. |
| Store implementations | Implement `SessionStore::pending_outbox_page` with an exclusive cursor and a fixed upper height for each pass. Keep delivery acknowledgements durable. |
| Adapters | Keep the registered descriptor stable, bound external calls and tolerate repeated collection after a lost response. |

## Validation

The Linux release checks use the locked workspace and CKB 0.209.0.

```bash
cargo fmt --all --check
cargo check --locked --workspace --all-targets
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --workspace
cargo test --locked --manifest-path integrations/cellscript/Cargo.toml
scripts/myelin_production_gate.sh --profile ckb --out target/validation
```

The default workspace suite passed 788 tests. With process fixtures enabled,
the core gate passed 809 Rust tests, 11 Python checks and 121 transfer process
invocations. The independent CellScript adapter passed five tests. The devnet
gate exercised 22 court transactions and 34 script checks, then packaged
the replay evidence.

This release run excluded Teeworlds, browser conformance, the container and
offline build lanes, and external compiler reproduction.
