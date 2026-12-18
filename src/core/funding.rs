use bitcoin::{OutPoint, Txid};
use protocol_builder::types::Utxo;
use std::rc::Rc;
use tracing::warn;

use crate::{
    config::configs::FundingSettings,
    errors::BitcoinCoordinatorError,
    types::{CoordinatedTx, CoordinatorNews, FundingData, TransactionState},
};

/// Storage operations the funding manager needs.
pub trait FundingStorage {
    /// Read every funding-queue record in insertion order, across all channels.
    fn read_funding_records(&self) -> Result<Vec<FundingData>, BitcoinCoordinatorError>;

    /// The funding-queue record of `outpoint`, if any, in any channel.
    fn get_funding_record(
        &self,
        outpoint: &OutPoint,
    ) -> Result<Option<FundingData>, BitcoinCoordinatorError>;

    /// Append a new funding record of `channel` with `spent = false`, keyed by the UTXO's `OutPoint`.
    fn append_funding(&self, utxo: Utxo, channel: &str) -> Result<(), BitcoinCoordinatorError>;

    /// Toggle the spent flag. Resolves `outpoint` to a funding-queue record, or failing that to a live
    /// chain-tip speedup's `SpeedupContext.spent`.
    fn set_spent(&self, outpoint: OutPoint, spent: bool) -> Result<(), BitcoinCoordinatorError>;

    /// Remove every funding record of `channel`, or of every channel when `channel` is `None`.
    fn clear_funding_records(&self, channel: Option<&str>) -> Result<(), BitcoinCoordinatorError>;

    /// On finalization of the speedup, replace every funding record whose outpoint matches one of the speedup's
    /// `funding_inputs` with a single new funding record holding the speedup's change output.
    fn replace_funding_on_finalize(&self, txid: Txid) -> Result<(), BitcoinCoordinatorError>;
}

pub struct FundingManager {
    settings: FundingSettings,
    storage: Rc<dyn FundingStorage>,
}

impl FundingManager {
    pub fn new(settings: FundingSettings, storage: Rc<dyn FundingStorage>) -> Self {
        Self { settings, storage }
    }

    /// Validate `utxo` and append it as an unspent funding record of `channel`. A UTXO already registered, in any channel,
    /// is ignored with `DuplicateFundingUtxo`.
    pub fn set_funding(
        &self,
        utxo: Utxo,
        channel: &str,
    ) -> Result<Option<CoordinatorNews>, BitcoinCoordinatorError> {
        if let Err(news) = self.validate(&utxo) {
            warn!("FundingManager: invalid funding utxo: {:?}", utxo);
            return Ok(Some(news));
        }
        let outpoint = OutPoint::new(utxo.txid, utxo.vout);
        if let Some(existing) = self.storage.get_funding_record(&outpoint)? {
            warn!(
                "FundingManager: funding utxo {} already registered in channel {}; ignored",
                outpoint, existing.channel
            );
            return Ok(Some(CoordinatorNews::DuplicateFundingUtxo {
                txid: outpoint.txid,
                vout: outpoint.vout,
                channel: existing.channel,
            }));
        }
        self.storage.append_funding(utxo, channel)?;
        Ok(None)
    }

    /// Remove the funding records of every channel.
    pub fn clear_funding(&self) -> Result<(), BitcoinCoordinatorError> {
        self.storage.clear_funding_records(None)
    }

    /// Remove the funding records of `channel` only.
    pub fn clear_funding_channel(&self, channel: &str) -> Result<(), BitcoinCoordinatorError> {
        self.storage.clear_funding_records(Some(channel))
    }

    /// True when `channel` has any funding record, spent or not.
    pub fn has_funding(&self, channel: &str) -> Result<bool, BitcoinCoordinatorError> {
        Ok(self
            .storage
            .read_funding_records()?
            .iter()
            .any(|r| r.channel == channel))
    }

    /// True when any record in the funding queue comes from `txid`.
    pub fn is_funding_tx(&self, txid: Txid) -> Result<bool, BitcoinCoordinatorError> {
        Ok(self
            .storage
            .read_funding_records()?
            .iter()
            .any(|r| r.utxo.txid == txid))
    }

    /// First-call. Returns the chosen UTXO of `channel` and a boolean. The bool is `true` for Speedup-kind
    /// records and `false` for plain Funding-kind records. This is because combine is only valid
    ///  when the primary is Speedup-kind. Other channels are never looked at.
    ///
    /// - Pass 1: latest live speedup of `channel` in SpeedupList that is not being replaced and not already spent.
    /// - Pass 2: first unspent record of `channel` in the funding queue. `is_speedup` reflects `from_speedup`.
    /// - `None`: no funding available in `channel`.
    pub fn get_funding(
        &self,
        speedups: &[CoordinatedTx],
        channel: &str,
    ) -> Result<Option<(Utxo, bool)>, BitcoinCoordinatorError> {
        // Pass 1: live unspent chain tip of this channel from SpeedupList.
        for tx in speedups
            .iter()
            .rev()
            .filter(|t| t.funding_channel() == Some(channel))
        {
            if !matches!(
                tx.state,
                TransactionState::InMempool
                    | TransactionState::Confirmed
                    | TransactionState::Finalized
            ) {
                continue;
            }
            let ctx = tx.speedup_kind()?.context();
            if tx.has_live_replacement(speedups) || ctx.spent {
                continue;
            }
            let utxo = tx.speedup_change_utxo()?;
            self.storage
                .set_spent(OutPoint::new(utxo.txid, utxo.vout), true)?;
            return Ok(Some((utxo, true)));
        }

        // Pass 2: first unspent record of this channel in the funding queue. A user-provided UTXO (`from_speedup =
        // false`) or a finalized speedup's change moved in by `replace_funding_on_finalize` (`true`).
        for record in self.storage.read_funding_records()? {
            if record.spent || record.channel != channel {
                continue;
            }
            let utxo = record.utxo;
            self.storage
                .set_spent(OutPoint::new(utxo.txid, utxo.vout), true)?;
            return Ok(Some((utxo, record.from_speedup)));
        }

        // No funding available.
        Ok(None)
    }

    /// Second-call when the primary alone cannot cover fee + dust. Returns the next unspent user-provided
    /// funding record of `channel` (never a speedup-derived one, never another channel's) and marks it spent.
    /// Does not auto-release on `None`.
    pub fn get_combine_funding(
        &self,
        channel: &str,
    ) -> Result<Option<Utxo>, BitcoinCoordinatorError> {
        for record in self.storage.read_funding_records()? {
            if record.from_speedup || record.spent || record.channel != channel {
                continue;
            }
            let utxo = record.utxo;
            self.storage
                .set_spent(OutPoint::new(utxo.txid, utxo.vout), true)?;
            return Ok(Some(utxo));
        }
        Ok(None)
    }

    /// Unmark each UTXO in `utxos` when a build fails partway through.
    pub fn release_marks(&self, utxos: &[Utxo]) -> Result<(), BitcoinCoordinatorError> {
        for u in utxos {
            // Mark as unspent
            self.storage
                .set_spent(OutPoint::new(u.txid, u.vout), false)?;
        }
        Ok(())
    }

    /// Release every funding input of `tx`.
    pub fn mark_parents_unspent(&self, tx: &CoordinatedTx) -> Result<(), BitcoinCoordinatorError> {
        let k = tx.speedup_kind()?;
        self.release_marks(&k.context().funding_inputs)
    }

    /// On finalization of the speedup, replace every funding record whose utxo matches one of the speedup's
    /// `funding_inputs` with a single new funding record holding the speedup's change output.
    pub fn replace_on_finalize(&self, txid: Txid) -> Result<(), BitcoinCoordinatorError> {
        self.storage.replace_funding_on_finalize(txid)
    }

    // ---------------------------------------------------------------------
    // Private
    // ---------------------------------------------------------------------

    fn validate(&self, utxo: &Utxo) -> Result<(), CoordinatorNews> {
        if utxo.amount < self.settings.min_funding_amount_sats {
            Err(CoordinatorNews::InvalidFundingUtxo {
                amount: utxo.amount,
                min_required: self.settings.min_funding_amount_sats,
            })
        } else {
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        config::configs::{CoordinatorStorageSettings, FundingSettings},
        core::storage::CoordinatorStorage,
        test_utils::{utxo, StorageTestConfig},
        types::{FeeInfo, SpeedupContext, SpeedupKind, TxKind, DEFAULT_FUNDING_CHANNEL},
    };
    use bitcoin::{
        absolute::LockTime,
        hashes::{sha256d, Hash},
        transaction::Version,
        Amount, Transaction, Txid,
    };

    const MIN: u64 = 10_000;
    const CH: &str = DEFAULT_FUNDING_CHANNEL;

    // -----------------------------------------------------------------
    // Helpers
    // -----------------------------------------------------------------

    fn settings() -> FundingSettings {
        FundingSettings {
            min_funding_amount_sats: MIN,
        }
    }

    fn make_manager() -> (FundingManager, Rc<CoordinatorStorage>) {
        let backend = StorageTestConfig::new();
        let storage = Rc::new(CoordinatorStorage::new(
            backend.get_raw_storage(),
            CoordinatorStorageSettings::default(),
        ));
        let mgr = FundingManager::new(settings(), Rc::clone(&storage) as Rc<dyn FundingStorage>);
        (mgr, storage)
    }

    fn get_funding(mgr: &FundingManager, storage: &CoordinatorStorage) -> Option<(Utxo, bool)> {
        get_funding_in(mgr, storage, CH)
    }

    fn get_funding_in(
        mgr: &FundingManager,
        storage: &CoordinatorStorage,
        channel: &str,
    ) -> Option<(Utxo, bool)> {
        mgr.get_funding(storage.get_speedups_ordered().unwrap().as_slice(), channel)
            .unwrap()
    }

    fn det_txid(seed: u8) -> Txid {
        Txid::from_raw_hash(sha256d::Hash::hash(&[seed; 32]))
    }

    fn speedup_tx(
        seed: u8,
        state: TransactionState,
        funding_input: Utxo,
        change_sats: u64,
    ) -> CoordinatedTx {
        speedup_tx_in(seed, state, funding_input, change_sats, CH)
    }

    fn speedup_tx_in(
        seed: u8,
        state: TransactionState,
        funding_input: Utxo,
        change_sats: u64,
        channel: &str,
    ) -> CoordinatedTx {
        let txid = det_txid(seed);
        let tx = Transaction {
            version: Version::TWO,
            lock_time: LockTime::ZERO,
            input: vec![],
            output: vec![bitcoin::TxOut {
                value: Amount::from_sat(change_sats),
                script_pubkey: bitcoin::ScriptBuf::new(),
            }],
        };
        CoordinatedTx {
            txid,
            tx,
            kind: TxKind::Speedup(SpeedupKind::CPFP {
                parents: vec![],
                context: SpeedupContext {
                    funding_inputs: vec![funding_input],
                    replaced_by: None,
                    bump_fee_used: 1.0,
                    parent_data: vec![],
                    spent: false,
                    channel: channel.to_string(),
                },
            }),
            state,
            broadcast_block_height: None,
            target_block_height: 0,
            stuck_in_mempool_blocks: None,
            confirmation_trigger: None,
            settled_block_height: None,
            fail_guard_until: None,
            retry_count: 0,
            fee_info: FeeInfo {
                fee: 0,
                fee_rate: 1,
                package_fee_rate: 1,
                weight: 100,
            },
            context: "test".to_string(),
        }
    }

    // Funding records live in their own OutPoint-keyed store. The test UTXOs and single-output speedups
    // all use vout 0, so the record is looked up at (txid, 0).
    fn funding_spent(storage: &CoordinatorStorage, txid: Txid) -> bool {
        storage
            .get_funding_record(&OutPoint::new(txid, 0))
            .unwrap()
            .expect("funding record must exist")
            .spent
    }

    fn speedup_spent(storage: &CoordinatorStorage, txid: Txid) -> bool {
        storage
            .get_tx_by_id(txid)
            .unwrap()
            .unwrap()
            .speedup_kind()
            .unwrap()
            .context()
            .spent
    }

    // A user adds funding UTXOs (valid and below-min), the manager hands them out in queue order,
    // marks them spent, exhausts the queue, and correctly resets after clear_funding.
    #[test]
    fn test_funding_lifecycle() {
        let (mgr, storage) = make_manager();

        // Below-min is rejected with news; nothing is stored.
        let news = mgr.set_funding(utxo(MIN - 1), CH).unwrap();
        assert!(matches!(
            news,
            Some(CoordinatorNews::InvalidFundingUtxo { .. })
        ));
        assert!(!mgr.has_funding(CH).unwrap());

        // Two valid UTXOs are stored in insertion order.
        mgr.set_funding(utxo(MIN * 5), CH).unwrap();
        mgr.set_funding(utxo(MIN * 3), CH).unwrap();
        assert!(mgr.has_funding(CH).unwrap());

        // Pass 2 returns the first UTXO and marks it spent; queue order is preserved.
        let (first, is_speedup) = get_funding(&mgr, &storage).unwrap();
        assert!(!is_speedup);
        assert_eq!(first.amount, MIN * 5);
        assert!(funding_spent(&storage, first.txid));

        let (second, is_speedup) = get_funding(&mgr, &storage).unwrap();
        assert!(!is_speedup);
        assert_eq!(second.amount, MIN * 3);
        assert!(funding_spent(&storage, second.txid));

        // Both exhausted.
        assert!(get_funding(&mgr, &storage).is_none());

        // clear_funding wipes the queue; new funding can be added afterwards.
        mgr.clear_funding().unwrap();
        assert!(!mgr.has_funding(CH).unwrap());
        mgr.set_funding(utxo(MIN * 2), CH).unwrap();
        assert!(mgr.has_funding(CH).unwrap());
    }

    // A live InMempool speedup (chain-tip) is always preferred over the user-provided queue.
    // Once the chain tip is being replaced or is ToDispatch (not yet live), the manager falls
    // through to the queue.
    #[test]
    fn test_chain_tip_preferred_over_queue() {
        let (mgr, storage) = make_manager();

        let q = utxo(MIN * 10);
        mgr.set_funding(q.clone(), CH).unwrap();

        // A ToDispatch speedup is NOT live. Pass 1 must skip it and return the queue.
        let s_pending = speedup_tx(0, TransactionState::ToDispatch, q.clone(), MIN * 9);
        storage.insert_speedup(s_pending.clone()).unwrap();
        let (got, is_speedup) = get_funding(&mgr, &storage).unwrap();
        assert!(
            !is_speedup,
            "ToDispatch speedup must not count as chain tip"
        );
        assert_eq!(got.txid, q.txid);
        storage
            .set_spent(OutPoint::new(q.txid, q.vout), false)
            .unwrap(); // reset for next sub-scenario

        // An InMempool speedup is the chain tip and takes priority over the queue.
        let s1 = speedup_tx(1, TransactionState::InMempool, q.clone(), MIN * 8);
        storage.insert_speedup(s1.clone()).unwrap();

        let (got, is_speedup) = get_funding(&mgr, &storage).unwrap();
        assert!(is_speedup, "InMempool speedup must be preferred over queue");
        assert_eq!(got.txid, s1.txid);
        assert_eq!(got.amount, MIN * 8);
        assert!(speedup_spent(&storage, s1.txid));
        assert!(
            !funding_spent(&storage, q.txid),
            "queue UTXO must be untouched"
        );

        // Mark s1 as being replaced (and reset spent so pass 1 would otherwise pick it).
        let mut s1_replaced = storage.get_tx_by_id(s1.txid).unwrap().unwrap();
        if let TxKind::Speedup(SpeedupKind::CPFP {
            ref mut context, ..
        }) = s1_replaced.kind
        {
            context.replaced_by = Some(det_txid(99));
            context.spent = false;
        }
        storage.update_tx(&s1_replaced).unwrap();

        // Pass 1 skips the replaced tip; pass 2 returns the queue UTXO.
        let (got2, is_speedup2) = get_funding(&mgr, &storage).unwrap();
        assert!(
            !is_speedup2,
            "replaced tip must be skipped; fall through to queue"
        );
        assert_eq!(got2.txid, q.txid);
        assert!(funding_spent(&storage, q.txid));

        // Both sources exhausted.
        assert!(get_funding(&mgr, &storage).is_none());
    }

    // Three CPFP rounds. Each round the chain tip advances as speedups go InMempool and finalize.
    // replace_on_finalize keeps the funding queue pointing at the latest change output. A mismatch
    // on replace_on_finalize is also verified at the end.
    #[test]
    fn test_cpfp_chain_multi_round() {
        let (mgr, storage) = make_manager();

        // Round 1: fresh start, no speedups. Pass 2 returns the user's queue UTXO.
        let q1_amount = MIN * 100;
        mgr.set_funding(utxo(q1_amount), CH).unwrap();
        let (q1, is_speedup) = get_funding(&mgr, &storage).unwrap();
        assert!(!is_speedup);
        assert_eq!(q1.amount, q1_amount);

        // Build S1 consuming Q1.
        let c1_sats = q1_amount - 1_000;
        let s1 = speedup_tx(1, TransactionState::InMempool, q1.clone(), c1_sats);
        storage.insert_speedup(s1.clone()).unwrap();

        // Round 2: S1 is the live chain tip. Pass 1 returns S1's change.
        let (s1_change, is_speedup) = get_funding(&mgr, &storage).unwrap();
        assert!(is_speedup);
        assert_eq!(s1_change.txid, s1.txid);
        assert_eq!(s1_change.amount, c1_sats);
        assert!(speedup_spent(&storage, s1.txid));

        // Build S2 consuming S1's change.
        let c2_sats = c1_sats - 1_000;
        let s2 = speedup_tx(2, TransactionState::InMempool, s1_change.clone(), c2_sats);
        storage.insert_speedup(s2.clone()).unwrap();

        // S1 finalizes: queue entry for Q1 is replaced with S1's change.
        let mut s1_final = storage.get_tx_by_id(s1.txid).unwrap().unwrap();
        s1_final.state = TransactionState::Finalized;
        storage.update_tx(&s1_final).unwrap();
        mgr.replace_on_finalize(s1.txid).unwrap();

        // Round 3: S1 finalized+spent, S2 live. Pass 1 returns S2's change.
        let (s2_change, is_speedup) = get_funding(&mgr, &storage).unwrap();
        assert!(is_speedup);
        assert_eq!(s2_change.txid, s2.txid);
        assert_eq!(s2_change.amount, c2_sats);
        assert!(speedup_spent(&storage, s2.txid));

        // Build S3 consuming S2's change.
        let c3_sats = c2_sats - 1_000;
        let s3 = speedup_tx(3, TransactionState::InMempool, s2_change.clone(), c3_sats);
        storage.insert_speedup(s3.clone()).unwrap();

        // S2 finalizes: queue advances from S1's change to S2's change.
        let mut s2_final = storage.get_tx_by_id(s2.txid).unwrap().unwrap();
        s2_final.state = TransactionState::Finalized;
        storage.update_tx(&s2_final).unwrap();
        mgr.replace_on_finalize(s2.txid).unwrap();

        // Funding queue now holds S2's change as the single entry.
        let records = storage.read_funding_records().unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].utxo.txid, s2.txid);

        // replace_on_finalize on a tx whose funding_inputs don't match any queue entry
        // is treated defensively: warn + Ok(()), queue untouched.
        let unrelated = speedup_tx(9, TransactionState::Finalized, utxo(MIN * 50), MIN * 40);
        storage.insert_tx(unrelated.clone()).unwrap();
        mgr.replace_on_finalize(unrelated.txid).unwrap();
        let records_after = storage.read_funding_records().unwrap();
        assert_eq!(records_after.len(), 1);
        assert_eq!(records_after[0].utxo.txid, s2.txid);
    }

    // A sub-minimum leftover sits at the front of the queue. A second UTXO is added by the user. get_funding
    // picks the leftover as primary; get_combine_funding picks the second as the combine partner. On build
    // failure, release_marks restores both. When there is no combine partner at all, get_combine_funding
    // returns None and auto-releases the primary.
    #[test]
    fn test_combine_leftover_sweep_and_release() {
        let (mgr, storage) = make_manager();

        // A sub-minimum leftover enters the queue directly.
        let leftover = utxo(MIN / 2);
        storage.append_funding(leftover.clone(), CH).unwrap();

        // A proper second UTXO from the user.
        let q2 = utxo(MIN * 5);
        mgr.set_funding(q2.clone(), CH).unwrap();

        // get_funding returns the leftover (first unspent in queue).
        let (primary, is_speedup) = get_funding(&mgr, &storage).unwrap();
        assert!(!is_speedup);
        assert_eq!(primary.txid, leftover.txid);
        assert!(funding_spent(&storage, leftover.txid));
        assert!(!funding_spent(&storage, q2.txid));

        // get_combine_funding skips the already-spent leftover via the spent filter and returns Q2.
        let secondary = mgr.get_combine_funding(CH).unwrap().unwrap();
        assert_eq!(secondary.txid, q2.txid);
        assert!(funding_spent(&storage, q2.txid));

        // Build failure: release_marks restores both entries.
        mgr.release_marks(&[primary, secondary]).unwrap();
        assert!(!funding_spent(&storage, leftover.txid));
        assert!(!funding_spent(&storage, q2.txid));

        // With only one UTXO in the queue, combine returns None and DOES NOT release.
        mgr.clear_funding().unwrap();
        mgr.set_funding(utxo(MIN * 3), CH).unwrap();
        let (sole, is_speedup) = get_funding(&mgr, &storage).unwrap();
        assert!(!is_speedup);
        let combine = mgr.get_combine_funding(CH).unwrap();
        assert!(
            combine.is_none(),
            "no second entry means no combine partner"
        );
        assert!(
            funding_spent(&storage, sole.txid),
            "primary stays spent on combine None — caller owns the release"
        );
        // Caller releases explicitly.
        mgr.release_marks(std::slice::from_ref(&sole)).unwrap();
        assert!(!funding_spent(&storage, sole.txid));
    }

    // get_funding claims a UTXO (marks it spent); the build later fails. mark_parents_unspent must
    // restore the spent flag so the next tick can retry with the same UTXO. The cycle then completes:
    // funding is re-claimed and the second build succeeds via get_funding returning the same UTXO again.
    #[test]
    fn test_failed_build_releases_funding() {
        let (mgr, storage) = make_manager();

        mgr.set_funding(utxo(MIN * 4), CH).unwrap();
        let (claimed, is_speedup) = get_funding(&mgr, &storage).unwrap();
        assert!(!is_speedup);
        assert!(funding_spent(&storage, claimed.txid));

        // A speedup in ToDispatch references the claimed UTXO as its funding input.
        let s = speedup_tx(5, TransactionState::ToDispatch, claimed.clone(), MIN * 2);
        storage.insert_speedup(s.clone()).unwrap();

        // Build fails: mark_parents_unspent releases the funding record.
        mgr.mark_parents_unspent(&s).unwrap();
        assert!(!funding_spent(&storage, claimed.txid));

        // Next round: same UTXO is available again.
        let (reclaimed, is_speedup) = get_funding(&mgr, &storage).unwrap();
        assert!(!is_speedup);
        assert_eq!(reclaimed.txid, claimed.txid);

        // A chain-tip speedup's context.spent is also released correctly via release_marks.
        let tip = speedup_tx(6, TransactionState::InMempool, reclaimed.clone(), MIN * 3);
        storage.insert_speedup(tip.clone()).unwrap();
        let (tip_funding, is_speedup) = get_funding(&mgr, &storage).unwrap();
        assert!(is_speedup);
        assert!(speedup_spent(&storage, tip.txid));
        mgr.release_marks(&[tip_funding]).unwrap();
        assert!(!speedup_spent(&storage, tip.txid));
    }

    // S1 is InMempool with a tiny change that cannot cover the next speedup fee alone. A
    // second user-provided queue UTXO Q2 is present. get_funding returns S1's chain-tip
    // change; get_combine_funding picks Q2. S2 is built with both as funding_inputs. When
    // S2 finalize, replace_on_finalize removes both old funding records and replaces them with
    // a single record pointing to S2's change output.
    #[test]
    fn test_combined_funding_and_replace_on_finalize() {
        let (mgr, storage) = make_manager();

        // A prior speedup's change is already in the funding queue, spent because S1
        // already consumed it when S1 was originally built.
        let s_prev_change = utxo(MIN * 50);
        storage.append_funding(s_prev_change.clone(), CH).unwrap();
        storage
            .set_spent(OutPoint::new(s_prev_change.txid, s_prev_change.vout), true)
            .unwrap();

        // S1: InMempool, consumes s_prev_change, tiny change output.
        let s1_change_sats = MIN / 3;
        let s1 = speedup_tx(
            1,
            TransactionState::InMempool,
            s_prev_change.clone(),
            s1_change_sats,
        );
        storage.insert_speedup(s1.clone()).unwrap();

        // Q2: fresh user-provided queue UTXO.
        let q2 = utxo(MIN * 20);
        mgr.set_funding(q2.clone(), CH).unwrap();

        // Pass 1: S1's chain-tip change is returned; S1.context.spent is set.
        let (chain_tip, is_speedup) = get_funding(&mgr, &storage).unwrap();
        assert!(is_speedup);
        assert_eq!(chain_tip.txid, s1.txid);
        assert_eq!(chain_tip.amount, s1_change_sats);
        assert!(speedup_spent(&storage, s1.txid));

        // s_prev_change is already spent → skipped. Q2 is the combine partner.
        let secondary = mgr.get_combine_funding(CH).unwrap().unwrap();
        assert_eq!(secondary.txid, q2.txid);
        assert!(funding_spent(&storage, q2.txid));

        // Build S2 with both funding inputs.
        let s2_change_sats = MIN * 10;
        let mut s2 = speedup_tx(
            2,
            TransactionState::InMempool,
            chain_tip.clone(),
            s2_change_sats,
        );
        if let TxKind::Speedup(SpeedupKind::CPFP {
            ref mut context, ..
        }) = s2.kind
        {
            context.funding_inputs = vec![chain_tip.clone(), secondary.clone()];
        }
        storage.insert_speedup(s2.clone()).unwrap();

        // S1 finalizes: s_prev_change funding record is replaced by a new record at
        // S1.txid carrying S1's change output (spent=true because S1.context.spent is true).
        let mut s1_fin = storage.get_tx_by_id(s1.txid).unwrap().unwrap();
        s1_fin.state = TransactionState::Finalized;
        storage.update_tx(&s1_fin).unwrap();
        mgr.replace_on_finalize(s1.txid).unwrap();

        let mid = storage.read_funding_records().unwrap();
        assert_eq!(mid.len(), 2, "S1's change + Q2 must both be in the queue");
        assert_eq!(mid[0].utxo.txid, s1.txid);
        assert!(mid[0].from_speedup, "S1's change is speedup-derived");
        assert_eq!(mid[1].utxo.txid, q2.txid);

        // S2 finalizes: both S1.txid and Q2.txid funding records are matched by
        // S2.funding_inputs and replaced by a single record for S2's change output.
        let mut s2_fin = storage.get_tx_by_id(s2.txid).unwrap().unwrap();
        s2_fin.state = TransactionState::Finalized;
        storage.update_tx(&s2_fin).unwrap();
        mgr.replace_on_finalize(s2.txid).unwrap();

        let final_records = storage.read_funding_records().unwrap();
        assert_eq!(
            final_records.len(),
            1,
            "both old records must be replaced by one"
        );
        assert_eq!(final_records[0].utxo.txid, s2.txid);
        assert!(
            final_records[0].from_speedup,
            "materialized from the finalized speedup's change"
        );
        assert!(
            !final_records[0].spent,
            "S2 was never claimed; spent stays false"
        );
        assert_eq!(final_records[0].utxo.amount, s2_change_sats);
    }

    // Two channels share one queue but never each other's funding. An unknown channel and an empty one behave the same
    // (no funding). Pass 2 and combine skip other channels' records even when they come first. Pass 1 only takes the tip
    // of its own channel. A finalized speedup's change goes back into the queue in the speedup's channel.
    #[test]
    fn test_channels_are_isolated() {
        let (mgr, storage) = make_manager();
        let (a, b) = ("a", "b");

        let qa = utxo(MIN * 10);
        let qb = utxo(MIN * 20);
        let qa2 = utxo(MIN * 11);
        mgr.set_funding(qa.clone(), a).unwrap();
        mgr.set_funding(qb.clone(), b).unwrap();
        mgr.set_funding(qa2.clone(), a).unwrap();
        assert!(mgr.has_funding(a).unwrap());
        assert!(mgr.has_funding(b).unwrap());
        assert!(!mgr.has_funding(CH).unwrap());
        assert!(!mgr.has_funding("never-created").unwrap());

        // The default channel and an unknown channel have nothing, though other channels do.
        assert!(get_funding_in(&mgr, &storage, CH).is_none());
        assert!(get_funding_in(&mgr, &storage, "never-created").is_none());

        // Channel b skips qa, which is first in the queue but in channel a. Combine for b finds no other b record.
        let (got, is_speedup) = get_funding_in(&mgr, &storage, b).unwrap();
        assert!(!is_speedup);
        assert_eq!(got.txid, qb.txid);
        assert!(!funding_spent(&storage, qa.txid));
        assert!(mgr.get_combine_funding(b).unwrap().is_none());
        assert!(!funding_spent(&storage, qa2.txid));

        // Channel a takes its own records in order: qa as primary, qa2 as combine partner.
        let (got, _) = get_funding_in(&mgr, &storage, a).unwrap();
        assert_eq!(got.txid, qa.txid);
        assert_eq!(mgr.get_combine_funding(a).unwrap().unwrap().txid, qa2.txid);
        mgr.release_marks(&[qa.clone(), qa2.clone(), qb.clone()])
            .unwrap();

        // A live speedup of channel a is the tip of channel a only. Channel b still gets its queue record.
        let sa = speedup_tx_in(1, TransactionState::InMempool, qa.clone(), MIN * 9, a);
        storage.insert_speedup(sa.clone()).unwrap();
        let (got, is_speedup) = get_funding_in(&mgr, &storage, b).unwrap();
        assert!(!is_speedup);
        assert_eq!(got.txid, qb.txid);
        assert!(!speedup_spent(&storage, sa.txid));
        let (got, is_speedup) = get_funding_in(&mgr, &storage, a).unwrap();
        assert!(is_speedup);
        assert_eq!(got.txid, sa.txid);

        // sa finalizes: qa is replaced, at its position, by sa's change, which stays in channel a. Channel b is untouched.
        let mut sa_final = storage.get_tx_by_id(sa.txid).unwrap().unwrap();
        sa_final.state = TransactionState::Finalized;
        storage.update_tx(&sa_final).unwrap();
        mgr.replace_on_finalize(sa.txid).unwrap();
        let records = storage.read_funding_records().unwrap();
        let summary: Vec<(Txid, &str)> = records
            .iter()
            .map(|r| (r.utxo.txid, r.channel.as_str()))
            .collect();
        assert_eq!(summary, vec![(sa.txid, a), (qb.txid, b), (qa2.txid, a)]);
        assert!(records[0].from_speedup);
        assert!(records[0].spent, "sa's change was already claimed");
    }

    // A UTXO already registered is never stored again, in its own channel or another: the record keeps its channel and
    // its spent flag. The amount check comes first. Another output of the same funding tx is a different UTXO.
    #[test]
    fn test_duplicate_funding_utxo_is_rejected() {
        let (mgr, storage) = make_manager();
        let (a, b) = ("a", "b");

        let q = utxo(MIN * 5);
        assert!(mgr.set_funding(q.clone(), a).unwrap().is_none());
        let (claimed, _) = get_funding_in(&mgr, &storage, a).unwrap();
        assert_eq!(claimed.txid, q.txid);

        let duplicate = CoordinatorNews::DuplicateFundingUtxo {
            txid: q.txid,
            vout: q.vout,
            channel: a.to_string(),
        };
        // Same channel: rejected, spent is not reset.
        assert_eq!(
            mgr.set_funding(q.clone(), a).unwrap(),
            Some(duplicate.clone())
        );
        assert!(funding_spent(&storage, q.txid));
        // Other channel: rejected, the news names the channel it already belongs to, and the record does not move.
        assert_eq!(mgr.set_funding(q.clone(), b).unwrap(), Some(duplicate));
        assert!(!mgr.has_funding(b).unwrap());
        let record = storage
            .get_funding_record(&OutPoint::new(q.txid, q.vout))
            .unwrap()
            .unwrap();
        assert_eq!(record.channel, a);
        assert!(record.spent);

        // A below-minimum UTXO is rejected for its amount, every time, and never stored.
        for _ in 0..2 {
            assert!(matches!(
                mgr.set_funding(utxo(MIN - 1), b).unwrap(),
                Some(CoordinatorNews::InvalidFundingUtxo { .. })
            ));
        }

        // Another output of the same funding tx is accepted, in any channel.
        let other_vout = Utxo::new(q.txid, 1, MIN * 5, &q.pub_key);
        assert!(mgr.set_funding(other_vout, b).unwrap().is_none());
        assert!(mgr.has_funding(b).unwrap());
        assert_eq!(storage.read_funding_records().unwrap().len(), 2);
    }

    // clear_funding_channel removes only that channel's records and keeps the others in order. Clearing an unknown channel
    // changes nothing. A cleared UTXO can be added again. clear_funding removes every channel.
    #[test]
    fn test_clear_funding_channel() {
        let (mgr, storage) = make_manager();
        let (a, b) = ("a", "b");

        let a1 = utxo(MIN * 2);
        let b1 = utxo(MIN * 3);
        let a2 = utxo(MIN * 4);
        let b2 = utxo(MIN * 6);
        for (u, ch) in [(&a1, a), (&b1, b), (&a2, a), (&b2, b)] {
            mgr.set_funding(u.clone(), ch).unwrap();
        }
        let txids = |storage: &CoordinatorStorage| -> Vec<Txid> {
            storage
                .read_funding_records()
                .unwrap()
                .iter()
                .map(|r| r.utxo.txid)
                .collect()
        };

        mgr.clear_funding_channel("never-created").unwrap();
        assert_eq!(txids(&storage), vec![a1.txid, b1.txid, a2.txid, b2.txid]);

        mgr.clear_funding_channel(a).unwrap();
        assert_eq!(txids(&storage), vec![b1.txid, b2.txid]);
        assert!(!mgr.has_funding(a).unwrap());
        assert!(storage
            .get_funding_record(&OutPoint::new(a1.txid, 0))
            .unwrap()
            .is_none());

        // A cleared UTXO is no longer registered, so it can be added again (here to the other channel).
        assert!(mgr.set_funding(a1.clone(), b).unwrap().is_none());
        assert_eq!(txids(&storage), vec![b1.txid, b2.txid, a1.txid]);

        mgr.clear_funding().unwrap();
        assert!(txids(&storage).is_empty());
        assert!(!mgr.has_funding(a).unwrap());
        assert!(!mgr.has_funding(b).unwrap());
    }
}
