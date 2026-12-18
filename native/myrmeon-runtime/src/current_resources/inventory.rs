//! Per-asset inventory discrepancy policy, called on the existing single writer.
//! Input is current inventory ONLY, never a free balance. Quantities are 1e-8 atoms.
//! This policy can withhold a capability, never grant one, trade, or book a fill.
use std::collections::{BTreeMap, BTreeSet};

pub type Atoms = i128;

/// The first finalized cut showing this exact shortage. A later confirmation
/// may only narrow the set of possible explanations, never move this cut.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Origin {
    pub wallet: String,
    pub chain: u64,
    pub height: u64,
    pub hash: String,
    pub claims: BTreeMap<String, String>,
    pub sells: BTreeSet<(String, String)>,
}
impl Origin {
    pub fn valid(&self) -> bool {
        !self.wallet.trim().is_empty() && self.chain != 0 && self.height != 0
            && self.hash.len() == 66 && self.hash.starts_with("0x")
            && self.hash[2..].bytes().all(|b| b.is_ascii_hexdigit())
            && self.claims.iter().all(|(i, c)| !i.is_empty() && !c.is_empty())
            && self.sells.iter().all(|(i, id)| self.claims.contains_key(i) && !id.is_empty())
    }
    pub fn covers(&self, height: u64, hash: &str) -> bool {
        height > 0 && height <= self.height && hash.len() == 66 && hash.starts_with("0x")
            && hash[2..].bytes().all(|b| b.is_ascii_hexdigit())
            && (height != self.height || self.hash.eq_ignore_ascii_case(hash))
    }
    pub fn follows(&self, earlier: &Self) -> bool {
        self.valid() && earlier.valid() && self.chain == earlier.chain
            && self.wallet == earlier.wallet && self.claims == earlier.claims
            && self.height > earlier.height && !self.hash.eq_ignore_ascii_case(&earlier.hash)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FirstShortage {
    pub origin: Origin,
    pub account: String,
    pub epoch: u64,
    pub generation: u64,
    pub version: u64,
    pub start: i64,
    pub expires: i64,
    pub owned: Atoms,
    pub total: Atoms,
}
impl FirstShortage {
    pub fn confirms(&self, prior: &Self, now: i64) -> bool {
        self.account == prior.account && self.epoch == prior.epoch
            && self.generation == prior.generation && self.version == prior.version
            && self.owned == prior.owned && self.total == prior.total
            && self.origin.sells == prior.origin.sells && self.origin.follows(&prior.origin)
            && prior.start < self.start && self.start <= now
            && now < prior.expires && now < self.expires
    }
}

// Keys are verified funding-domain and canonical asset identities from the host.
// Do not use a market display label, a bare "YES" or a user-supplied alias.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Gap {
    pub domain: String,
    pub asset: String,
    /// Funding/account identity bound into the incident and its resolution.
    pub account: String,
    pub epoch: u64,
    /// Writer generation that observed and persisted this incident.
    pub generation: u64,
    pub sample: u64,
    pub economic_sequence: u64,
    /// Per-asset evidence version under which this incident was confirmed.
    pub asset_version: u64,
    pub owned: Atoms,
    pub venue_total: Atoms,
    /// Verified own fill identities already booked for this asset when the gap
    /// was observed.  Later confirmed own fills are the evidence reference used
    /// for a durable, idempotent internal resolution.
    pub own_fills: BTreeSet<String>,
    /// Absent on legacy rows. They stay restricted, even if own_fills is empty.
    pub origin: Option<Origin>,
}
impl Gap {
    pub fn missing(&self) -> Option<Atoms> {
        if self.venue_total < 0 || self.owned <= self.venue_total { return None; }
        self.owned.checked_sub(self.venue_total)
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Cut<'a> {
    pub domain: &'a str,
    pub asset: &'a str,
    pub epoch: u64,
    pub generation: u64,
    pub sample: u64, // per-epoch observation counter, not wall time
    pub start_sequence: u64,
    /// Per-asset evidence version captured before the observation read.
    pub asset_version: u64,
    /// Account identity of the writer that observed this cut.
    pub account: &'a str,
    /// Own fill identities already booked before the observation read.
    pub own_fills: &'a BTreeSet<String>,
    pub origin: Option<&'a Origin>,
    pub observed_ns: u64,
    pub expires_ns: u64,
}
#[derive(Clone, Copy, Debug)]
pub struct Current {
    pub generation: u64,
    pub economic_sequence: u64,
    pub asset_version: u64,
    pub now_ns: u64,
}
#[derive(Clone, Copy, Debug)]
pub enum Inventory {
    // Caller still has unresolved fills, settlement, a queue gap or no total.
    Pending,
    // A first unexplained observation is Pending until independently checked.
    // Host attests a coherent gross total, resolves local fills, fees and
    // settlement and rules out lag for this asset before using this variant.
    Reconciled { owned: Atoms, venue_total: Atoms },
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Block { Recheck, Attribution, DependenciesUnknown, Scope }
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Update { Discard, Pending, Matched, Persist(Gap), Held }

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Entry {
    last_sample: Option<u64>,
    recheck: bool,
    gap: Option<Gap>,
    durable: bool,
    // Dispatch times use the writer monotonic clock, never receive time.
    after_ack: Option<(u64, Origin, String)>,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InventoryGuard {
    domain: String,
    epoch: u64,
    rows: BTreeMap<String, Entry>,
    affected: BTreeSet<String>,
}
// An explicit empty dependency set is valid for status, query and exact cancel
// only. A buy following a target position depends on the outcome AND its cash.
pub enum Check<'a> { InspectOrCancel, Trade(&'a [&'a str]), Unresolved }

impl InventoryGuard {
    // Initial state must come from authoritative current unresolved items in
    // the existing replay/checkpoint. Corrupt or missing replay is NOT empty.
    pub fn restore(domain: &str, epoch: u64, open: &[Gap]) -> Result<Self, &'static str> {
        Self::restore_with_recheck(domain, epoch, open, &[])
    }

    /// Restore durable ACTIVE gaps plus assets whose latest durable record is
    /// RESOLVED.  A resolved incident restarts as "awaiting a fresh valid
    /// observation" (recheck), never as unlocked; only a new accepted sample
    /// under a newer asset version can clear it.
    pub fn restore_with_recheck(
        domain: &str,
        epoch: u64,
        open: &[Gap],
        recheck: &[String],
    ) -> Result<Self, &'static str> {
        if domain.is_empty() { return Err("missing domain"); }
        let mut rows = BTreeMap::new();
        for gap in open {
            if gap.domain != domain || gap.asset.is_empty() || gap.account.is_empty()
                || gap.epoch > epoch ||
                gap.missing().is_none() || rows.contains_key(&gap.asset) {
                return Err("invalid or duplicate active inventory gap");
            }
            rows.insert(gap.asset.clone(), Entry {
                last_sample: (gap.epoch == epoch).then_some(gap.sample),
                gap: Some(gap.clone()), durable: true, recheck: false, after_ack: None,
            });
        }
        for asset in recheck {
            if asset.is_empty() { return Err("invalid inventory recheck asset"); }
            if rows.contains_key(asset) { continue; }
            rows.insert(asset.clone(), Entry {
                last_sample: None, recheck: true, gap: None, durable: false, after_ack: None,
            });
        }
        Ok(Self { domain: domain.to_owned(), epoch, affected: rows.keys().cloned().collect(), rows })
    }

    // Invoke after the native freshness, scope, stream and completeness checks.
    // Discarded observations cannot refresh the native fence or clear an item.
    pub fn observe(&mut self, cut: Cut<'_>, current: Current, fact: Inventory) -> Update {
        if cut.domain != self.domain || cut.asset.is_empty() || cut.epoch != self.epoch ||
           cut.generation != current.generation || cut.account.is_empty() ||
           cut.asset_version != current.asset_version ||
           current.now_ns < cut.observed_ns || current.now_ns >= cut.expires_ns {
            return Update::Discard;
        }
        let row = self.rows.entry(cut.asset.to_owned()).or_default();
        if row.last_sample.is_some_and(|last| cut.sample <= last) { return Update::Discard; }
        if let Some((ack, prior, account)) = &row.after_ack {
            if cut.observed_ns <= *ack || cut.account != account.as_str()
                || !cut.origin.is_some_and(|source| source.follows(prior)) {
                return Update::Discard;
            }
        }
        row.last_sample = Some(cut.sample);
        let Inventory::Reconciled { owned, venue_total } = fact else {
            self.affected.insert(cut.asset.to_owned());
            row.recheck = true;
            return Update::Pending;
        };
        if owned < 0 || venue_total < 0 {
            self.affected.insert(cut.asset.to_owned());
            row.recheck = true;
            return Update::Pending;
        }
        row.after_ack = None;
        row.recheck = false;
        if let Some(prior) = row.gap.as_ref() {
            // The record describes the original unresolved discrepancy. A fresh
            // balance is still the source of today's physical capacity.
            return if row.durable { Update::Held } else { Update::Persist(prior.clone()) };
        }
        if venue_total >= owned {
            self.affected.remove(cut.asset);
            return Update::Matched;
        }
        self.affected.insert(cut.asset.to_owned());
        let gap = Gap { domain: self.domain.clone(), asset: cut.asset.to_owned(),
            account: cut.account.to_owned(),
            epoch: cut.epoch, generation: cut.generation, sample: cut.sample,
            economic_sequence: cut.start_sequence,
            asset_version: cut.asset_version,
            own_fills: cut.own_fills.clone(), origin: cut.origin.cloned(),
            owned, venue_total };
        row.gap = Some(gap.clone());
        row.durable = false;
        Update::Persist(gap)
    }
    // Ack from the existing journal writer only, keyed by the exact fact.
    pub fn persisted(&mut self, gap: &Gap) -> bool {
        let Some(row) = self.rows.get_mut(&gap.asset) else { return false; };
        if row.gap.as_ref() != Some(gap) { return false; }
        row.durable = true;
        true
    }
    pub fn domain(&self) -> &str {
        &self.domain
    }
    pub fn gap(&self, asset: &str) -> Option<&Gap> {
        self.rows.get(asset).and_then(|row| row.gap.as_ref())
    }
    pub fn durable(&self, asset: &str) -> bool {
        self.rows.get(asset).is_some_and(|row| row.gap.is_some() && row.durable)
    }
    pub fn open_gaps(&self) -> impl Iterator<Item = &Gap> {
        self.rows.values().filter_map(|row| row.gap.as_ref())
    }
    pub fn rechecking(&self) -> impl Iterator<Item = &str> {
        self.rows
            .iter()
            .filter(|(_, row)| row.gap.is_none() && row.recheck)
            .map(|(asset, _)| asset.as_str())
    }
    /// First safe sample for a fresh or restored guard. Hosts must seed any
    /// in-memory sample counter from this so restored rows do not reject new
    /// observations after a restart.
    pub fn next_sample(&self) -> u64 {
        self.rows
            .values()
            .filter_map(|row| {
                let gap_sample = row.gap.as_ref().map(|gap| gap.sample);
                gap_sample.into_iter().chain(row.last_sample).max()
            })
            .max()
            .unwrap_or(0)
            .saturating_add(1)
    }
    // A separate, authorized, durably journalled attribution resolution must
    // reference this exact incident. A deposit alone is never that resolution.
    // Require a post-resolution cut before dropping the asset-level restriction.
    pub fn resolution_replayed(&mut self, gap: &Gap, ack_ns: u64, proof: &Origin) -> bool {
        let Some(first) = gap.origin.as_ref() else { return false; };
        if !proof.follows(first) { return false; }
        let Some(row) = self.rows.get_mut(&gap.asset) else { return false; };
        if !row.durable || row.gap.as_ref() != Some(gap) { return false; }
        row.after_ack = Some((ack_ns, proof.clone(), gap.account.clone()));
        row.gap = None;
        row.durable = false;
        row.recheck = true;
        true
    }
    // None means "no additional inventory veto". The host must always enforce
    // its original STOP, authorization, freshness, loss, capacity and OMS checks.
    pub fn veto(&self, domain: &str, check: Check<'_>) -> Option<Block> {
        if domain != self.domain { return Some(Block::Scope); }
        if self.affected.is_empty() { return None; }
        let assets = match check {
            Check::InspectOrCancel => return None,
            Check::Trade(assets) if !assets.is_empty() => assets,
            _ => return Some(Block::DependenciesUnknown),
        };
        let mut pending = false;
        for &key in assets {
            if key.is_empty() { return Some(Block::DependenciesUnknown); }
            if let Some(row) = self.rows.get(key) {
                if row.gap.is_some() { return Some(Block::Attribution); }
                pending |= row.recheck;
            }
        }
        pending.then_some(Block::Recheck)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const D: &str = "test:pm:pool-1";
    const A: &str = "token-A-yes";
    const B: &str = "token-B-yes";
    const U: i128 = 100_000_000;
    fn start() -> InventoryGuard { InventoryGuard::restore(D, 7, &[]).unwrap() }
    fn no_fills() -> &'static BTreeSet<String> {
        static F: std::sync::OnceLock<BTreeSet<String>> = std::sync::OnceLock::new();
        F.get_or_init(BTreeSet::new)
    }
    fn now() -> Current {
        Current { generation:3, economic_sequence:11, asset_version:4, now_ns:101 }
    }
    fn source(height: u64) -> Origin {
        Origin { wallet: "wallet".into(), chain: 137, height, hash: format!("0x{height:064x}"),
            claims: BTreeMap::new(), sells: BTreeSet::new() }
    }
    fn cut(sample:u64) -> Cut<'static> {
        static FIRST: std::sync::OnceLock<Origin> = std::sync::OnceLock::new();
        Cut { origin:Some(FIRST.get_or_init(|| source(10))),domain:D,asset:A,epoch:7,generation:3,sample,start_sequence:11,
              asset_version:4, account:"acct", own_fills:no_fills(),
              observed_ns:100,expires_ns:200 }
    }
    fn inventory(venue:i128) -> Inventory {
        Inventory::Reconciled { owned:6*U, venue_total:venue*U }
    }
    fn gap(g:&mut InventoryGuard) -> Gap {
        let Update::Persist(fact) = g.observe(cut(1),now(),inventory(4)) else { panic!() };
        assert_eq!(fact.missing(),Some(2*U));
        fact
    }
    #[test]
    fn b1_blocks_stale_sell_and_rebuy_but_not_independent_resources() {
        let mut g=start();
        assert_eq!(g.veto(D,Check::Unresolved),None);
        let item=gap(&mut g);
        assert_eq!(g.veto(D,Check::Trade(&[A])),Some(Block::Attribution));
        assert_eq!(g.veto(D,Check::Trade(&["pUSD",A])),Some(Block::Attribution));
        for asset in [B,"token-A-no","pUSD"] {
            assert_eq!(g.veto(D,Check::Trade(&[asset])),None);
        }
        assert_eq!(g.veto(D,Check::InspectOrCancel),None);
        assert_eq!(g.veto(D,Check::Unresolved),Some(Block::DependenciesUnknown));
        assert_eq!(g.veto("other",Check::Trade(&[B])),Some(Block::Scope));
        assert!(g.persisted(&item));
    }
    #[test]
    fn a_locked_offer_or_extra_inventory_does_not_reduce_the_total() {
        let mut g=start();
        assert_eq!(g.observe(cut(1),now(),inventory(6)),Update::Matched);
        assert_eq!(g.observe(cut(2),now(),inventory(8)),Update::Matched);
        assert_eq!(g.veto(D,Check::Trade(&[A])),None);
    }
    #[test]
    fn local_fill_lag_is_temporary_and_a_stale_cut_cannot_reopen() {
        let mut g=start();
        assert_eq!(g.observe(cut(2),now(),Inventory::Pending),Update::Pending);
        for invalid in [cut(1),cut(2), Cut{asset_version:3,..cut(3)}, Cut{expires_ns:101,..cut(3)},
                        Cut{epoch:6,..cut(3)},Cut{domain:"other",..cut(3)},Cut{generation:2,..cut(3)},
                        Cut{account:"",..cut(3)}] {
            assert_eq!(g.observe(invalid,now(),inventory(6)),Update::Discard);
        }
        // The whole-account sequence is audit only.  Another asset's economic
        // event advances it without invalidating this asset's evidence version.
        let other_sequence = Cut{start_sequence:20,..cut(3)};
        assert_eq!(g.observe(other_sequence,Current{asset_version:4,..now()},inventory(6)),Update::Matched);
        assert_eq!(g.veto(D,Check::Trade(&[A])),None);
        // Re-open the same scenario for the remaining assertions.
        let mut g=start();
        assert_eq!(g.observe(cut(2),now(),Inventory::Pending),Update::Pending);
        assert_eq!(g.veto(D,Check::Trade(&[A])),Some(Block::Recheck));
        assert_eq!(g.veto(D,Check::Trade(&[B])),None);
        assert_eq!(g.observe(cut(3),now(),Inventory::Reconciled{owned:4*U,venue_total:4*U}),Update::Matched);
        assert_eq!(g.veto(D,Check::Trade(&[A])),None);
    }
    #[test]
    fn replayed_shortage_needs_specific_resolution_and_a_new_sample() {
        let mut g=start();
        let item=gap(&mut g);
        assert!(!g.resolution_replayed(&item, 99, &source(11)));
        assert_eq!(g.observe(cut(2),now(),inventory(6)),Update::Persist(item.clone()));
        assert!(g.persisted(&item));
        let mut restored=InventoryGuard::restore(D,8,&[item.clone()]).unwrap();
        assert_eq!(restored.observe(Cut{epoch:8,..cut(3)},now(),inventory(6)),Update::Held);
        assert_eq!(restored.veto(D,Check::Trade(&[A])),Some(Block::Attribution));
        assert_eq!(restored.veto(D,Check::Trade(&[B])),None);
        assert!(!restored.resolution_replayed(&Gap{sample:9,..item.clone()}, 99, &source(11)));
        assert!(restored.resolution_replayed(&item, 99, &source(11)));
        assert_eq!(restored.veto(D,Check::Trade(&[A])),Some(Block::Recheck));
        assert_eq!(restored.observe(Cut{epoch:8,origin:Some(&source(12)),..cut(4)},now(),inventory(6)),Update::Matched);
        assert_eq!(restored.veto(D,Check::Trade(&[A])),None);
    }
    #[test]
    fn malformed_or_misbound_restored_records_are_refused() {
        let item=gap(&mut start());
        assert!(InventoryGuard::restore("other",8,&[item.clone()]).is_err());
        assert!(InventoryGuard::restore(D,6,&[item.clone()]).is_err());
        assert!(InventoryGuard::restore(D,8,&[item.clone(),item.clone()]).is_err());
        assert!(InventoryGuard::restore(D,8,&[Gap{venue_total:6*U,..item}]).is_err());
    }
    #[test]
    fn fact_carries_generation_and_restore_seeds_the_sample_counter() {
        let mut g=start();
        let item=gap(&mut g);
        assert_eq!(item.generation, 3);
        assert_eq!(g.next_sample(), 2);
        let restored=InventoryGuard::restore(D,7,&[item.clone()]).unwrap();
        assert_eq!(restored.next_sample(), 2);
        assert!(restored.gap(A).is_some());
        assert!(restored.durable(A));
        // A restarted host that reuses the old sample number must be ignored.
        let mut restored=restored;
        assert_eq!(restored.observe(cut(1),now(),inventory(6)),Update::Discard);
        assert_eq!(restored.observe(cut(2),now(),inventory(6)),Update::Held);
    }
    #[test]
    fn resolved_record_restores_as_recheck_and_needs_a_fresh_observation() {
        let mut g=start();
        let item=gap(&mut g);
        assert!(g.persisted(&item));
        let mut restored=InventoryGuard::restore_with_recheck(D,8,&[],&[A.to_owned()]).unwrap();
        assert!(restored.gap(A).is_none());
        assert_eq!(restored.veto(D,Check::Trade(&[A])),Some(Block::Recheck));
        assert_eq!(restored.veto(D,Check::Trade(&[B])),None);
        // A fresh accepted observation for the same asset clears recheck; a
        // still-short one persists a new gap under the newer version.
        let first=Cut{epoch:8,asset_version:9,..cut(1)};
        assert_eq!(restored.observe(first,Current{asset_version:9,..now()},Inventory::Pending),Update::Pending);
        assert_eq!(restored.veto(D,Check::Trade(&[A])),Some(Block::Recheck));
        assert_eq!(restored.observe(Cut{sample:2,..first},Current{asset_version:9,..now()},inventory(6)),Update::Matched);
        assert_eq!(restored.veto(D,Check::Trade(&[A])),None);
    }
    #[test]
    fn gap_records_account_asset_version_and_own_fill_evidence_reference() {
        let mut g=start();
        let mut fills=BTreeSet::new();
        fills.insert("137:0xabc:0".to_owned());
        let mut first=cut(1);
        first.own_fills=&fills;
        let Update::Persist(item)=g.observe(first,now(),inventory(4)) else { panic!() };
        assert_eq!(item.account,"acct");
        assert_eq!(item.asset_version,4);
        assert_eq!(item.own_fills, fills);
        assert_eq!(item.economic_sequence,11);
    }

    #[test]
    fn ack_crossing_or_unproven_reads_cannot_release() {
        let mut g = start();
        let item = gap(&mut g);
        assert!(g.persisted(&item));
        assert!(g.resolution_replayed(&item, 100, &source(11)));
        let fresh = source(12);
        let c = Cut { origin: Some(&fresh), observed_ns: 101, ..cut(2) };
        for invalid in [Cut { observed_ns: 99, ..c }, Cut { observed_ns: 100, ..c },
                        Cut { account: "other", ..c }, Cut { origin: None, ..c }, cut(2)] {
            assert_eq!(g.observe(invalid, now(), inventory(6)), Update::Discard);
            assert_eq!(g.veto(D, Check::Trade(&[A])), Some(Block::Recheck));
        }
        assert_eq!(g.observe(c, now(), Inventory::Pending), Update::Pending);
        assert_eq!(g.veto(D, Check::Trade(&[B])), None);
        assert_eq!(g.observe(Cut { sample: 3, ..c }, now(), inventory(6)), Update::Matched);
    }
    #[test]
    fn shortage_requires_progress_with_same_facts_and_scope() {
        let first = FirstShortage { origin: source(10), account: "acct".into(), epoch: 2,
            generation: 3, version: 4, start: 5, expires: 10, owned: 6, total: 4 };
        let later = FirstShortage { origin: source(11), start: 6, expires: 11, ..first.clone() };
        assert!(later.confirms(&first, 7));
        assert!(!later.confirms(&first, 10));
        for bad in [FirstShortage { origin: source(10), ..later.clone() },
                    FirstShortage { generation: 4, ..later.clone() },
                    FirstShortage { version: 5, ..later.clone() },
                    FirstShortage { account: "other".into(), ..later.clone() },
                    FirstShortage { total: 3, ..later.clone() }] {
            assert!(!bad.confirms(&first, 7));
        }
    }
}
