use super::*;
use myrmeon_core::oms::OrderEntry;
use std::sync::Arc;
type Cursor = (Arc<()>, u64);
type Row = Arc<(OrderEntry, Option<ResourceExposure>)>;
// Keep references to the original row and cut. Only a later exception
// needs the expanded ReflectedFills proof for the existing prior_credit rule.
#[derive(Default, Clone, Debug)]
pub(crate) struct Proofs {
    rows: Arc<BTreeMap<LogicalOrderId, Row>>,
    cut: Option<(Arc<Snapshot>, ResourceStamp, AssetId, Bases)>,
}
impl Proofs {
    pub(crate) fn bind(
        &mut self,
        snapshot: Arc<Snapshot>,
        stamp: ResourceStamp,
        core: &EconomicCore,
    ) {
        if !self.rows.is_empty() {
            self.cut = Some((snapshot, stamp, core.config().quote.clone(), bases(core)));
        }
    }
    pub(crate) fn get(&self, id: &LogicalOrderId) -> Option<ReflectedFills> {
        let (o, e) = self.rows.get(id)?.as_ref();
        let (snapshot, stamp, quote, bases) = self.cut.as_ref()?;
        let e = e.as_ref()?;
        reflect_booked_fills(
            quote,
            bases.get(&o.instrument)?.as_ref(),
            snapshot,
            stamp,
            o,
            e,
            e.worst,
            None,
        )
        .ok()?
        .newly
    }
    pub(crate) fn restore_debits(
        &self,
        inputs: &ResourceInputs,
        baseline: &BTreeMap<LogicalOrderId, Cash>,
    ) -> Option<BTreeMap<LogicalOrderId, Cash>> {
        let mut result = None;
        for id in inputs.current.keys() {
            if let Some(e) = self.rows.get(id).and_then(|row| row.1.as_ref()) {
                result
                    .get_or_insert_with(|| baseline.clone())
                    .insert(*id, e.worst);
            }
        }
        result
    }
}
type Bases = BTreeMap<InstrumentId, Option<AssetId>>;

#[derive(Debug, Clone)]
pub(crate) struct Selection {
    cursor: Cursor,
    ids: BTreeSet<LogicalOrderId>,
    bases: Bases,
}

fn bases(core: &EconomicCore) -> Bases {
    core.order_assets()
        .0
        .map(|k| (k.clone(), core.instrument_base(k).cloned()))
        .collect()
}

pub(crate) fn rows<'a>(
    core: &'a EconomicCore,
    subset: Option<&'a Selection>,
) -> Box<dyn Iterator<Item = (&'a LogicalOrderId, &'a OrderEntry)> + 'a> {
    if let Some(set) = subset {
        return Box::new(
            set.ids
                .iter()
                .map(move |id| (id, core.order(id).expect("checked selection"))),
        );
    }
    Box::new(core.orders())
}

impl Selection {
    pub(crate) fn updated(&self, core: &EconomicCore) -> Option<Self> {
        let edits = core.resource_edits(&self.cursor)?;
        if bases(core) != self.bases {
            return None;
        }
        let mut next = self.clone();
        next.ids.extend(edits);
        next.cursor = core.resource_cursor();
        Some(next)
    }
}

pub(crate) struct Delta {
    pub retire: Proofs,
    reset: bool,
    selection: Selection,
    entries: Vec<(LogicalOrderId, OrderEntry, Option<ResourceExposure>)>,
    quote: AssetId,
}

#[derive(Default)]
pub(crate) struct Sender(Option<Cursor>);
impl Sender {
    pub(crate) fn prepare(&self, core: &EconomicCore) -> Delta {
        let edits = self
            .0
            .as_ref()
            .and_then(|cursor| core.resource_edits(cursor));
        let reset = edits.is_none();
        let changed: Box<dyn Iterator<Item = _> + '_> = match edits {
            Some(ids) => Box::new(ids.map(|id| (id, core.order(&id).unwrap()))),
            None => Box::new(core.orders().map(|(id, o)| (*id, o))),
        };
        let entries =
            changed
                .map(|(id, o)| {
                    let exposure = order_worst(core, o).ok().flatten().map(|(asset, worst)| {
                        ResourceExposure {
                            owner: o.strategy.clone(),
                            asset,
                            worst,
                        }
                    });
                    (id, o.clone(), exposure)
                })
                .collect();
        Delta {
            retire: Default::default(),
            reset,
            entries,

            quote: core.config().quote.clone(),
            selection: Selection {
                cursor: core.resource_cursor(),
                bases: bases(core),
                ids: Default::default(),
            },
        }
    }
    pub(crate) fn sent(&mut self, core: &EconomicCore) {
        self.0 = Some(core.resource_cursor());
    }
}

#[derive(Default)]
pub(crate) struct Index {
    retired: Proofs,
    rows: BTreeMap<LogicalOrderId, Row>,
}
#[derive(Default)]
pub(crate) struct Prepared {
    pub selection: Option<Selection>,
    pub proofs: Proofs,
}
impl Prepared {
    pub(crate) fn valid(&self, core: &EconomicCore, accepted: &BTreeSet<AssetId>) -> bool {
        self.selection.as_ref().is_some_and(|s| {
            core.resource_edits(&s.cursor)
                .is_some_and(|mut it| it.next().is_none())
                && s.bases == bases(core)
                && accepted.contains(&core.config().quote)
                && s.bases
                    .values()
                    .all(|a| a.as_ref().is_some_and(|v| accepted.contains(v)))
        })
    }
}
impl Index {
    pub(crate) fn update(&mut self, delta: &mut Delta, input: &mut WatchInput) {
        // Drop the previous cut off the writer after the next dispatch.
        self.retired = std::mem::take(&mut delta.retire);
        if delta.reset {
            self.rows.clear();
        }
        for (id, o, e) in delta.entries.drain(..) {
            self.rows.insert(id, Arc::new((o, e)));
        }
        append_watch(input, self.rows.values().map(|row| &row.0));
    }
    // The observer only prepares evidence. The writer checks the cut and the
    // exact order cursor before accepting it. A stale result takes the full fold.
    pub(crate) fn verify(&self, mut d: Delta, s: &Snapshot) -> Prepared {
        let mut p = Prepared::default();
        let Some(cut) = s.pm_cut.as_ref() else {
            return p;
        };
        if !s.pm_orders_observed {
            return p;
        }
        let proofs = Arc::make_mut(&mut p.proofs.rows);
        for (id, row) in &self.rows {
            let (o, e) = row.as_ref();
            let base = d
                .selection
                .bases
                .get(&o.instrument)
                .and_then(Option::as_ref);
            // A canceled or proven-unsent zero-fill order needs no receipt.
            // A matching wallet row must still reach the conflict classifier.
            if o.product == Product::PredictionClaim
                && o.state.is_terminal()
                && o.fills.is_empty()
                && o.filled_qty.is_zero()
                && o.reserved_cash.is_zero()
                && o.reserved_qty.is_zero()
                && o.reserved_fee.is_zero()
                && base.is_some()
                && !o.venue_order_id.as_ref().is_some_and(|venue| {
                    s.orders
                        .contains(&(o.instrument.as_str().to_owned(), venue.clone()))
                })
            {
                continue;
            }
            let complete = || -> Option<()> {
                let e = e.as_ref()?;
                if !o.state.is_terminal()
                    || !o.terminal_fills_complete()
                    || !o.reserved_cash.is_zero()
                    || !o.reserved_qty.is_zero()
                    || !o.reserved_fee.is_zero()
                    || o.product != Product::PredictionClaim
                    || (o.side == Side::Sell && base != Some(&e.asset))
                    || s.orders
                        .contains(&(o.instrument.as_str().to_owned(), o.venue_order_id.clone()?))
                {
                    return None;
                }
                if o.fills.len() != 1 {
                    let costs = covered_fills_now(&d.quote, base, s, o, e, e.worst).ok()?;
                    let total = costs
                        .values()
                        .try_fold(Cash::ZERO, |sum, x| sum.checked_add(*x).ok())?;
                    let qty = o
                        .fills
                        .iter()
                        .try_fold(Cash::ZERO, |sum, f| sum.checked_add(f.qty).ok())?;
                    return (costs.len() == o.fills.len()
                        && total == e.worst
                        && qty == o.filled_qty)
                        .then_some(());
                }
                // Single-fill orders need no set for duplicate detection.
                // Reuse the original debit and canonical-receipt checks.

                let f = &o.fills[0];
                if f.qty != o.filled_qty
                    || !coverage_matches(cut, s.pm_fill_coverage.get(&f.native_trade_id)?, o, f)
                {
                    return None;
                }
                let (asset, cost) = fill_asset_debit(&d.quote, base, o, f)?;
                (asset == e.asset && cost == e.worst && cost.is_positive()).then_some(())
            };
            if complete().is_some() {
                proofs.insert(*id, row.clone());
            } else {
                d.selection.ids.insert(*id);
            }
        }
        p.selection = Some(d.selection);
        p
    }
}
