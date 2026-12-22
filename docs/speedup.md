# Speedups

A speedup is a transaction the coordinator builds and broadcasts to pull a stuck parent into a block faster. There are two kinds: CPFP (Child-Pays-For-Parent) and RBF (Replace-By-Fee). This document explains when each is used, how speedups are funded, and how their fees are computed. For the overall tick flow see [architecture.md](architecture.md); for the rules behind the choices see [design.md](design.md).

## Why speedups exist

A transaction can stall in the mempool when its fee rate is too low for current demand. The coordinator does not edit the original transaction. Instead it attaches more fee from a separate funding UTXO:

- CPFP: a child transaction spends an output of the stuck parent and pays a high fee, so a miner must include both to collect it.
- RBF: a replacement transaction spends the same inputs as a previous speedup but pays more, evicting the old one from the mempool.

Only `NeedsSpeedup` parents get speedup coverage. A `Normal` transaction is never boosted automatically (the application can still attach its own CPFP through `dispatch_without_speedup`).

## The anchor and the funding input

A first CPFP has two inputs:

| Input | Source | Purpose |
|---|---|---|
| Anchor | An output of the parent (`NeedsSpeedup`) transaction. | Ties the child to the parent so they confirm together. |
| Funding | The operator funding UTXO registered via `add_funding` or `add_funding_to_channel`, from the parent's funding channel. | Pays the extra fee. |
| Funding | The operator funding UTXO registered via `add_funding` or `add_funding_to_channel`, from the parent's funding channel. | Pays the extra fee. |

The change output of that CPFP becomes the funding input of the next boost. This forms the funding chain.

## The funding chain

Funding flows forward through a chain of change outputs. The operator registers one UTXO; each speedup spends the current chain tip and leaves a new change output as the next tip.

```mermaid
flowchart LR
    F[Operator funding UTXO] --> C1[CPFP 1 change]
    C1 --> C2[Boost 2 change]
    C2 --> C3[Boost 3 change]
    C3 --> dots[...]
```

Rules that keep the chain pointing at reality:

- The funding lookup walks from the live chain tip and skips speedups that are `Failed` or already replaced (`replaced_by` set), so the next boost chains off the actual live tip.
- When a speedup finalizes, its change output replaces the base funding entry, so the chain advances to the finalized output.
- When the funding cannot pay the next fee and it is the change of a speedup, the coordinator adds the channel's next user funding UTXO as a second input (`combine`). Otherwise, or with no UTXO left to add, it releases the funding and emits `InsufficientFunds { channel, .. }`; the parent stays pending and is retried on the next tick. A user UTXO that cannot pay is never combined, so it blocks its channel until fees drop: `min_funding_amount_sats` must cover at least one CPFP.

## Funding channels

Funding is split into named channels. Each channel is an independent funding chain: its own funding UTXOs, chain tip, CPFPs and boosts, ancestor count, CPFP-or-RBF choice, and pre-built speedup in flight.

A parent picks its channel when dispatched: `dispatch_with_speedup_on_channel` takes a name, while `dispatch_with_speedup` and `dispatch` use `DEFAULT_FUNDING_CHANNEL` (`"default"`). Funding is added the same way, with `add_funding_to_channel` or `add_funding` for the default. The default channel is an ordinary channel.

A channel exists from its first funding UTXO. Every speedup covering a parent spends only its channel's funding and the change of its channel's speedups. A batch CPFP never mixes channels.

A channel that cannot pay does not borrow: with no funding it waits with `FundingNotAvailable { channel }`, and with funding too small it gets `InsufficientFunds { channel, .. }`. News is deduplicated by value, so each channel reports once.

A UTXO belongs to one channel only. Registering an outpoint already in the queue, in any channel, is refused with `DuplicateFundingUtxo`, which names the channel it is in.

Channels separate funding, not transactions. Parents already linked on-chain (one spends another) still share a mempool cluster whatever their channels.

Each tick, boosts (step 5) and new CPFPs (step 6) run per channel, each channel on its own: one that is blocked or short of funding does not stop the others.
- When the funding cannot pay the next fee and it is the change of a speedup, the coordinator adds the channel's next user funding UTXO as a second input (`combine`). Otherwise, or with no UTXO left to add, it releases the funding and emits `InsufficientFunds { channel, .. }`; the parent stays pending and is retried on the next tick. A user UTXO that cannot pay is never combined, so it blocks its channel until fees drop: `min_funding_amount_sats` must cover at least one CPFP.

## Funding channels

Funding is split into named channels. Each channel is an independent funding chain: its own funding UTXOs, chain tip, CPFPs and boosts, ancestor count, CPFP-or-RBF choice, and pre-built speedup in flight.

A parent picks its channel when dispatched: `dispatch_with_speedup_on_channel` takes a name, while `dispatch_with_speedup` and `dispatch` use `DEFAULT_FUNDING_CHANNEL` (`"default"`). Funding is added the same way, with `add_funding_to_channel` or `add_funding` for the default. The default channel is an ordinary channel.

A channel exists from its first funding UTXO. Every speedup covering a parent spends only its channel's funding and the change of its channel's speedups. A batch CPFP never mixes channels.

A channel that cannot pay does not borrow: with no funding it waits with `FundingNotAvailable { channel }`, and with funding too small it gets `InsufficientFunds { channel, .. }`. News is deduplicated by value, so each channel reports once.

A UTXO belongs to one channel only. Registering an outpoint already in the queue, in any channel, is refused with `DuplicateFundingUtxo`, which names the channel it is in.

Channels separate funding, not transactions. Parents already linked on-chain (one spends another) still share a mempool cluster whatever their channels.

Each tick, boosts (step 5) and new CPFPs (step 6) run per channel, each channel on its own: one that is blocked or short of funding does not stop the others.

## The funding queue

The queue is persisted as an ordered list of `OutPoint`s (txid + vout), each resolving to a `FundingData` record stored under its own outpoint key. Funding records are not `CoordinatedTx` and do not live in the transaction store. All channels share the one queue; each record carries its `channel`, and every lookup below only looks at records and speedups of the requested channel.
The queue is persisted as an ordered list of `OutPoint`s (txid + vout), each resolving to a `FundingData` record stored under its own outpoint key. Funding records are not `CoordinatedTx` and do not live in the transaction store. All channels share the one queue; each record carries its `channel`, and every lookup below only looks at records and speedups of the requested channel.

- Keying by `OutPoint` means several UTXOs from the same funding transaction (same txid, different vouts) coexist. Registering two same-txid UTXOs stores both and both are handed out independently.
- `get_funding` first tries the channel's live speedup chain tip (pass 1), then the channel's records in queue order (pass 2). Each record carries `from_speedup`: `false` for a user UTXO, `true` for a finalized speedup's change materialized into the queue by `replace_funding_on_finalize`.
- `get_funding` first tries the channel's live speedup chain tip (pass 1), then the channel's records in queue order (pass 2). Each record carries `from_speedup`: `false` for a user UTXO, `true` for a finalized speedup's change materialized into the queue by `replace_funding_on_finalize`.
- `combine` (sweeping a second input when the primary alone cannot cover fee + dust) only pulls user-provided funding, never a speedup-derived record.
- A `spent` flag reserves a record for an in-flight build; it is reset on build failure so the next tick can reuse it.
- When a speedup finalizes, `replace_funding_on_finalize` silently removes the funding inputs it consumed and inserts its change, in the speedup's channel. These queue mutations emit no news: `TransactionEvicted` is reserved for settled `CoordinatedTx` records removed after `max_tracking_confirmations`, not funding UTXOs.
- When a speedup finalizes, `replace_funding_on_finalize` silently removes the funding inputs it consumed and inserts its change, in the speedup's channel. These queue mutations emit no news: `TransactionEvicted` is reserved for settled `CoordinatedTx` records removed after `max_tracking_confirmations`, not funding UTXOs.

## The mempool cluster limit

Bitcoin Core groups unconfirmed transactions that are linked to each other (a transaction, the ones it spends from, the ones that spend from it, and so on) into a cluster, and limits each cluster to 64 transactions. A transaction that would make its cluster exceed that is rejected. Older nodes, still present on the network, apply a stricter limit of 25 unconfirmed transactions, so the coordinator keeps 25 as its cap. A new speedup chains on the live tip of its channel, so its package is:

- the chain ancestors: every live (`InMempool`, not replaced) speedup of that channel plus every coordinator-tracked `InMempool` transaction they spend from, directly or through other such transactions;
- the chain ancestors: every live (`InMempool`, not replaced) speedup of that channel plus every coordinator-tracked `InMempool` transaction they spend from, directly or through other such transactions;
- for a first CPFP, each unconfirmed parent it covers and that parent's own unconfirmed ancestors not already counted (a confirmed parent adds nothing);
- the speedup itself.

`max_unconfirmed_ancestors` bounds that package. The default is 20, the maximum 25 (the limit of older nodes) and the minimum 2, because the smallest CPFP package is one unconfirmed parent plus the CPFP. Ancestors the coordinator does not track are not counted, and neither are the speedups of other channels: each channel's limit and CPFP-or-RBF choice are its own.

## CPFP versus RBF

Each boost is either a new CPFP or an RBF. The choice depends on whether a CPFP boost on the tip still fits `max_unconfirmed_ancestors`:

```mermaid
flowchart TD
    Stale{Tip stale and below cap?} -->|no| Skip[do nothing]
    Stale -->|yes| Count{chain ancestors + 1 > max_unconfirmed_ancestors?}
    Count -->|no| CPFP[Build boost as a new CPFP]
    Count -->|yes| RBF[Build boost as an RBF replacing the tip]
```

| Boost kind | Built when | Effect |
|---|---|---|
| CPFP | The chain ancestors plus the boost itself fit `max_unconfirmed_ancestors`. | Adds another child on top of the chain tip. |
| RBF | A CPFP boost would exceed `max_unconfirmed_ancestors`. | Replaces the chain tip in place, reusing its inputs and paying more. It adds no ancestor, so it always fits. |

A boost is considered only when the live tip has aged at least `min_blocks_before_resend_speedup` blocks and its package fee rate (`package_fee_rate`) is still below `max_feerate_sat_vb`.

When an RBF is dispatched, its predecessor gets `replaced_by` set so the funding walk and the staleness check skip it. The replaced chain is settled `Failed` later, when the RBF finalizes.

## Batch coverage and a dead parent

`create_cpfp_batch` builds, per funding channel, one CPFP whose anchor inputs spend an output from each pending `NeedsSpeedup` parent of that channel, so a single child accelerates the whole batch and `parents()` lists everyone it covers. If one covered parent disappears (an opponent double-spends its input, so the parent settles `Failed` and its output never exists), the batch CPFP is invalid, but the healthy parents must not be dropped with it.
`create_cpfp_batch` builds, per funding channel, one CPFP whose anchor inputs spend an output from each pending `NeedsSpeedup` parent of that channel, so a single child accelerates the whole batch and `parents()` lists everyone it covers. If one covered parent disappears (an opponent double-spends its input, so the parent settles `Failed` and its output never exists), the batch CPFP is invalid, but the healthy parents must not be dropped with it.

- The dispatcher fails the child pre-send when a tracked parent is already `Failed` (the `ParentFailed` outcome).
- For a first CPFP the engine rebuilds: drop only the parents that have themselves settled `Failed`, and re-queue the rest for a fresh CPFP. A parent that is merely transiently absent (evicted but still inside its own guard window) is kept, so it is not built into the fresh CPFP yet but is picked up on a later pass once it returns; if it never returns it fails on its own window. A boost or RBF cascades instead, letting the first CPFP underneath do the rebuild.

This holds for a CPFP-of-CPFP chain and for an RBF over the batch, and it keeps each disappeared parent's guard window independent: the rebuild never waits on a second absent parent. The healthy parents of the batch do wait while the dead parent is still inside its guard window, up to `finality` blocks. Until the dead parent settles `Failed`, the batch CPFP stays `ToDispatch` (held by the parent gate), and by I2 no other speedup of that channel is built meanwhile. This is deliberate: if the reorg reverts, the parent re-confirms, the CPFP is sent as built, and no funding is lost.
This holds for a CPFP-of-CPFP chain and for an RBF over the batch, and it keeps each disappeared parent's guard window independent: the rebuild never waits on a second absent parent. The healthy parents of the batch do wait while the dead parent is still inside its guard window, up to `finality` blocks. Until the dead parent settles `Failed`, the batch CPFP stays `ToDispatch` (held by the parent gate), and by I2 no other speedup of that channel is built meanwhile. This is deliberate: if the reorg reverts, the parent re-confirms, the CPFP is sent as built, and no funding is lost.

## A CPFP that fails to build or is rejected

A first CPFP can fail because of one of its parents: its build fails (any protocol builder error), or it builds but the node keeps rejecting it with every input intact until its retries run out. The coordinator cannot tell which parent caused it, so it isolates them instead of dropping the batch.

- A failed build never aborts the tick. The funding it marked as spent is released.
- A failed CPFP with several parents: each parent is marked `isolated` (in `TxKind::NeedsSpeedup`) and kept at the front of the pending list.
- `create_cpfp_batch` builds an isolated parent alone, as a normal one-parent CPFP with normal retries. Non-isolated parents keep batching together.
- A failed CPFP with one parent: that parent is the cause. It leaves the pending list, stays dispatched without acceleration, and `SpeedupFailed { parent_txid, parent_context }` reports it.
- A boost that fails to build releases its new funding, reports the protocol parents it carried (only an RBF carries them) with `SpeedupFailed`, and its tip is never boosted again.

## Fee model

Speedup fees use a plain package-rate model. The fee covers the combined virtual size of the parents and the child at the chosen rate:

```
total_fee = (sum_parent_vsizes + child_vsize) * fee_rate
```

On top of that base:

| Term | Effect |
|---|---|
| `chain_diff_fee` | Tops up for the fee already paid by earlier unconfirmed speedups in the chain. |
| `bump_fee` multiplier (`bump_fee_percentage`) | Escalates multiplicatively on each successive boost. |
| BIP-125 bandwidth floor | For RBF only, the replacement must out-pay the predecessor by the network relay increment. |

The rate itself is bounded on both ends:

- Lower bound: `min_safe_fee_rate`. Used as the floor and as the fallback when the node has no fee estimate. Every boost must also out-pay its predecessor, so the rate is floored at `max(network_rate, predecessor_rate + 1)`.
- Upper bound: `max_feerate_sat_vb`. This is a cap on the package effective fee rate. A CPFP/RBF child pays the parents' shortfall too, so `compute_speedup_fee` clamps the child fee at `max_feerate_sat_vb * (parent_vbytes + child_vsize) - parent_credit`, which keeps the parents-plus-child package at `max_feerate_sat_vb` sat/vB and flags the result as capped.

Each speedup stores two rates in its `FeeInfo`:

- `fee_rate` is the child transaction's own standalone rate (`fee_paid / child_vsize`).
- `package_fee_rate` is the effective rate of the whole package the child funds, `(parent_credit + fee_paid) / (parent_vbytes + child_vsize)`.

## Reaching the cap

Escalation stops once the package rate reaches `max_feerate_sat_vb`:

- A boost whose package rate would exceed the cap is saved at the cap, and `MaxFeeRateReached` is emitted against it carrying the capped `package_fee_rate`.

## One pre-built speedup per channel at a time
## One pre-built speedup per channel at a time

Building and broadcasting are split across ticks: a boost or CPFP is built and saved `ToDispatch` in one tick (steps 5 and 6) and broadcast in the next (step 4). At most one pre-built speedup per funding channel is in flight at a time, and `create_cpfp_batch` skips a channel if any of its speedups is already `ToDispatch`. The reasons are covered by invariants I1, I2, and I3 in [design.md](design.md).
Building and broadcasting are split across ticks: a boost or CPFP is built and saved `ToDispatch` in one tick (steps 5 and 6) and broadcast in the next (step 4). At most one pre-built speedup per funding channel is in flight at a time, and `create_cpfp_batch` skips a channel if any of its speedups is already `ToDispatch`. The reasons are covered by invariants I1, I2, and I3 in [design.md](design.md).
