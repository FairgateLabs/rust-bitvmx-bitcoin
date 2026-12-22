# Architecture

How the coordinator is put together and how a single `tick()` moves transactions through their lifecycle. This document describes the present behavior. For the rules and reasons behind it, see [design.md](design.md). For the speedup subsystem in depth, see [speedup.md](speedup.md).

## What the coordinator does

`BitcoinCoordinator` sits between application code and a Bitcoin node. The application registers signed transactions; the coordinator broadcasts them, follows each one on-chain, keeps stuck ones moving with CPFP/RBF speedups, and reports every state change back as news. All progress happens inside `tick()`, which the application calls on a timer.

## Components

`BitcoinCoordinator` owns two engines. Both engines hold an `Rc<EngineContext>`, so they share one set of services and one storage handle.

```mermaid
flowchart TD
    App[Application code] -->|register, tick, ack| Coord[BitcoinCoordinator]
    Coord --> TE[TransactionEngine]
    Coord --> SE[SpeedupEngine]
    TE --> CTX[EngineContext shared]
    SE --> CTX
    CTX --> Mon[Monitor]
    CTX --> Disp[Dispatcher]
    CTX --> Fee[FeeManager]
    CTX --> Fund[FundingManager]
    CTX --> Store[CoordinatorStorage]
    Mon --> Node[(Bitcoin node, -txindex=1)]
    Disp --> Node
    Store --> Backend[(storage-backend)]
```

| Component | Responsibility |
|---|---|
| `BitcoinCoordinator` | Public API. Orchestrates the tick. Holds the two engines. |
| `TransactionEngine` | Reviews and dispatches non-speedup transactions (`Normal`, `NeedsSpeedup`). |
| `SpeedupEngine` | Reviews speedups, dispatches them, and builds CPFP/RBF boosts. |
| `EngineContext` | Shared service bundle. Both engines see the same storage, funding, dispatcher, and fee state. |
| `Monitor` (external) | Indexes blocks and mempool, answers per-transaction status. From `bitvmx-transaction-monitor`. |
| `Dispatcher` | Structural pre-checks, parent gating, and the actual RPC broadcast. |
| `FeeManager` | Network fee rate and speedup fee math. |
| `FundingManager` | Tracks the spendable funding UTXO chain of each funding channel. |
| `CoordinatorStorage` | Persists `CoordinatedTx` records and news through `storage-backend`. |

## The unit of work: `CoordinatedTx`

Every transaction the coordinator knows about is a `CoordinatedTx`. Its `kind` decides which engine owns it and what the coordinator may do with it.

| `TxKind` | Meaning | Owned by |
|---|---|---|
| `Normal` | Plain transaction, no speedup support. | `TransactionEngine` |
| `NeedsSpeedup { data, isolated, channel }` | Parent that wants a CPFP. Carries signing/UTXO metadata until the CPFP is built. `isolated` is set after a failed multi-parent CPFP, so it gets a CPFP of its own. `channel` is the funding channel that pays its speedups (see [speedup.md](speedup.md)). | `TransactionEngine` |
| `Speedup(CPFP \| RBF)` | A speedup the coordinator built. | `SpeedupEngine` |

Funding UTXOs are not `CoordinatedTx` records. They live in a separate funding queue keyed by their `OutPoint` (txid + vout), so several UTXOs from the same funding transaction coexist. Each record belongs to one funding channel, and each channel is an independent funding chain. See [speedup.md](speedup.md) for the queue and channel model.

## Transaction lifecycle

A `CoordinatedTx` carries a `TransactionState`. The forward path is `ToDispatch -> InMempool -> Confirmed -> Finalized`. The remaining edges exist for crash recovery, mempool eviction, and reorgs.

```mermaid
%%{init: {'flowchart': {'curve': 'catmullRom'}}}%%
stateDiagram-v2
    [*] --> ToDispatch
    ToDispatch --> InMempool: broadcasted
    InMempool --> Confirmed: mined
    Confirmed --> Finalized: confirmations reached
    Finalized --> [*]: evicted

    InMempool --> ToDispatch: not found (eviction)
    Confirmed --> InMempool: reorg 
    Confirmed --> ToDispatch: deep reorg

    ToDispatch --> Failed: fatal
    InMempool --> Failed: RBF
    Failed --> [*]: evicted

    ToDispatch --> Confirmed: crash recovery
    ToDispatch --> Finalized: crash recovery
    InMempool --> Finalized: confirmed faster than one tick
```

| State | Meaning |
|---|---|
| `ToDispatch` | Registered, not yet broadcast (or re-queued for re-broadcast). |
| `InMempool` | Accepted by the node, waiting to be mined. |
| `Confirmed` | Mined, below the finality threshold. |
| `Finalized` | Reached the monitor's `finality` confirmations. Treated as permanent. |
| `Failed` | Terminal failure. Settled by classification or RBF cleanup. |

`Finalized` and `Failed` are terminal for processing; records sit there until `max_tracking_confirmations` blocks pass, then storage evicts them and emits `TransactionEvicted`. A client `Failed` tx dispatched again is registered from scratch, replacing its old record.

## The tick pipeline

`tick()` first advances the monitor and returns early if the monitor has not caught up with the chain (`is_ready()` is false). Once ready, it cleans up acknowledged news and runs six steps in a fixed order. Review steps never broadcast; dispatch steps never decide finality. The order is load-bearing and is explained in [design.md](design.md).

The coordinator's clock is the monitor's indexed height. It is unknown until the first `tick()`, so the coordinator must tick once before any other API call (a `dispatch*` call before that returns an error).

```mermaid
%%{init: {'flowchart': {'curve': 'step'}}}%%
flowchart LR
    A[monitor.tick] --> B{is_ready?}
    B -- no --> Z[return]
    B -- yes --> C[cleanup_news]
    C --> S1[1. review_active]
    S1 --> S2[2. review_speedups]
    S2 --> S3[3. dispatch_pending]
    S3 --> S4[4. dispatch_pending_speedups]
    S4 --> S5[5. boost_if_stale]
    S5 --> S6[6. create_cpfp_batch]
```

| Step | Method | What it does | Dispatches? |
|---|---|---|---|
| 1 | `review_active` | Reads chain status of in-flight `Normal` / `NeedsSpeedup` txs. Applies reorg, finalize, confirm, and not_found transitions. | No |
| 2 | `review_speedups` | Same review for speedups. Re-queues evicted speedups, settles replaced RBF chains. | No |
| 3 | `dispatch_pending` | Broadcasts `ToDispatch` non-speedups whose `target_block_height` is reached. | Yes |
| 4 | `dispatch_pending_speedups` | Broadcasts `ToDispatch` speedups built in a prior tick or re-queued in step 2. | Yes |
| 5 | `boost_if_stale` | Per funding channel: if the channel's live speedup tip is stale, builds one boost (CPFP or RBF) on it and saves it `ToDispatch`. A channel whose boost settled `Failed` in step 4 is skipped this tick. | No (saves only) |
| 6 | `create_cpfp_batch` | Per funding channel: builds one CPFP covering that channel's pending `NeedsSpeedup` parents and saves it `ToDispatch`. A batch never mixes channels. | No (saves only) |

Steps 3 and 4 are ordered parent-before-child: a re-dispatched parent is sent before its CPFP, and the CPFP follows on the next tick, once the mempool snapshot shows the parent. Steps 5 and 6 only build and save; the broadcast happens on the next tick.

## Dispatch classification

When the dispatcher broadcasts a transaction it returns one of four outcomes. The engine, not the error string, decides what the outcome means by probing live node state. This requires the node to run with `-txindex=1`. The coordinator does not check it: construction makes no node call.

```mermaid
flowchart TD
    O{DispatchOutcome} -->|Success| Acc[mark_accepted: InMempool]
    O -->|Fatal| Fail0[fail_and_cascade: Failed]
    O -->|ParentFailed| PF[settle_failed_child: rebuild survivors or cascade]
    O -->|DispatchError raw| S1{getrawtransaction}
    S1 -->|Some 0| Acc
    S1 -->|Some n>=1| Conf[mark_already_confirmed: Confirmed]
    S1 -->|None| S2{inputs still unspent?}
    S2 -->|funding input gone| Frec[fail_and_cascade, recreate funding]
    S2 -->|external/parent input gone| Fext[fail_and_cascade, fail]
    S2 -->|all intact| S3{retry budget left?}
    S3 -->|yes| Retry[mark_as_retry, stays ToDispatch]
    S3 -->|no| Fbudget[fail_and_cascade: Failed]
```

| Outcome | Meaning | Action |
|---|---|---|
| `Success` | Node accepted the broadcast. | `InMempool`. |
| `Fatal(msg)` | Deterministic pre-send rejection (oversize, zero inputs). | `Failed` immediately, no node probe. |
| `ParentFailed(parent)` | A tracked parent whose output this child spends has already settled `Failed`. | Fail the child pre-send; a batch CPFP rebuilds a fresh CPFP over its surviving parents. See [speedup.md](speedup.md). |
| `DispatchError(raw)` | Node rejected for some other reason. | Classify against live node state, see below. |

Classification of a `DispatchError`:

1. `getrawtransaction(txid)` says the node already has it. `Some(0)` means the mempool already holds it, treat as accepted. `Some(n>=1)` means it is already mined, settle `Confirmed`.
2. The tx is absent, so a missing or spent input is definitive. A funding input gone means recreate funding; an external or parent input gone means fail. Both branches are first gated by the reorg-flap fail guard (see [design.md](design.md)). An RBF's inputs shared with its `InMempool` predecessor are not counted as gone.
3. Inputs are intact and the cause is unknown (fee or policy). Retry until `retry_attempts_sending_tx` is spent, then fail.

The `Failed` paths route through `fail_and_cascade`, which also settles every `ToDispatch` speedup that depends on the failed transaction.

## News

Every meaningful event is published as news. The application pulls news with `get_news(max_keys)` and must acknowledge each item with `ack_news()` after acting on it. `get_news` returns every unacknowledged client item on each call, so an item keeps reappearing until it is acknowledged. `max_keys` limits the monitor news to what is pending about the first `max_keys` transactions and block heights (`None` for all); coordinator news is always returned in full. Identical coordinator news is stored only once (deduplicated by value). Monitor news about internal CPFP/RBF speedup transactions is filtered out of what the client sees and acknowledged inside `get_news`, since nothing reads it and the monitor keeps every item until it is acknowledged. That speedup news counts toward `max_keys`, so a limited call can return fewer client items, and the next call moves on.

| News | Fired when |
|---|---|
| `TransactionStuckInMempool` | A non-speedup tx sits in the mempool past `stuck_in_mempool_blocks`. |
| `DispatchError` | A non-speedup tx failed to dispatch (after retries / on fatal / on input gone). |
| `SpeedupDispatchError` | A speedup failed to dispatch. |
| `SpeedupFailed` | A `NeedsSpeedup` parent cannot be sped up: its own CPFP failed to build or was rejected. It stays dispatched without acceleration. |
| `TransactionEvicted` | A settled record was removed after `max_tracking_confirmations`. |
| `MaxFeeRateReached` | A speedup's package rate hit the `max_feerate_sat_vb` cap; no further boosts. |
| `InvalidFundingUtxo` | `add_funding` / `add_funding_to_channel` got a UTXO below `min_funding_amount_sats`. |
| `DuplicateFundingUtxo` | `add_funding` / `add_funding_to_channel` got a UTXO already registered, in any channel. Carries the channel it belongs to. |
| `FundingNotAvailable` | A speedup was needed but its funding channel has no available funding UTXO. Carries the channel. |
| `InsufficientFunds` | The funding of a channel cannot cover the next speedup fee. Carries the channel. |
| `InvalidCancel` | A `cancel` request was refused (see the cancel rule in design.md). |
| `InvalidStateTransition` | A settle attempted an illegal state move (defensive). |
| `TxNotFound` / `EstimateFeerateTooHigh` | Lookup and fee-estimate edge reports. |

## Configuration

Tuning lives in `BitcoinSettings`. Every field is optional and falls back to the defaults in `src/config/settings.rs`. The groups that shape behavior:

| Group | Field | Role |
|---|---|---|
| `coordinator` | `retry_interval_seconds` | Minimum wall-clock gap between retry batches. |
| `coordinator` | `retry_attempts_sending_tx` | Retry budget before a transient failure becomes `Failed`. Reset when the tx is accepted. |
| `dispatcher` | `max_tx_weight` | Upper bound on broadcastable weight. Over it is `Fatal`. |
| `fee` | `min_safe_fee_rate` | Floor and fallback for the effective speedup fee rate. |
| `fee` | `max_feerate_sat_vb` | Hard cap on the speedup package fee rate (parents + child). |
| `fee` | `base_fee_multiplier` | Multiplier on the network estimate. |
| `speedup` | `max_unconfirmed_ancestors` | Maximum unconfirmed txs in a new speedup's package, counting the speedup itself. Bounds each CPFP batch; a boost switches to RBF when a CPFP boost would exceed it. Default 20, 5 below the node's limit of 25 as margin for untracked ancestors (see [speedup.md](speedup.md)). |
| `speedup` | `min_blocks_before_resend_speedup` | Blocks a speedup tip must age before it is boosted. |
| `speedup` | `bump_fee_percentage` | Fee escalation factor applied on each boost/RBF. |
| `funding` | `min_funding_amount_sats` | Minimum accepted funding UTXO size. Must cover at least one CPFP at the highest expected fee rate. This is the caller's responsibility. |
| `storage` | `max_tracking_confirmations` | Blocks a settled record is kept before eviction. |
| `monitor` | `finality` | Confirmations to reach `Finalized`. Also the fail-guard window. The lowest valid `confirmation_trigger`. |
| `monitor` | `max_monitoring_confirmations` | The highest valid `confirmation_trigger`. Must be at least `finality`. |

Settings must not change across a restart on the same storage. Several invariants assume the configuration that produced the persisted state is the one used to resume it.
