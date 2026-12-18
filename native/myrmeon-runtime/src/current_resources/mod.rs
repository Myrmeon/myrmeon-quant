//! Reusable policies for current resources. Only a veto or an upper bound is
//! returned. Existing authorizations, Core reservations and Gateway fences
//! remain mandatory. The application owns evidence, events and persistence.
pub mod inventory;
pub mod capacity;

#[cfg(test)]
mod tests {
    use super::capacity::*;
    use super::inventory as inv;
    fn cash() -> Input<'static> {
        Input { cut: Cut { scope:"account/pUSD/epoch-4", sample:11 },
            observed_ns:100, valid_until_ns:120, balance:Balance::Gross(150), debits:&[],
            pools:&[Pool{ strategy:"s",remaining:30 }], limits:&[Limit::Available(100)] }
    }
    #[test]
    fn a2_account_limit_and_personal_residual_after_deposit() {
        // No first-order limit. A single-order cap and an INDEPENDENT pool.
        assert_eq!(personal_capacity(&Input{balance:Balance::Gross(100),..cash()},101),Ok(70));
        assert_eq!(personal_capacity(&cash(),101),Ok(100));
        let order=Debit{id:"buy",owner:Owner::Personal,worst:80};
        let proof=Coverage{cut:cash().cut,id:"buy",reflected:80};
        for balance in [Balance::Gross(150),
            Balance::Net{total:150,free:70,coverage:&[proof],residual_disjoint:false},
            Balance::FreeOnly{free:70,coverage:&[proof]}] {
            let after=personal_capacity(&Input{balance,debits:&[order],..cash()},101).unwrap();
            assert_eq!(after,40);
            assert!(30<=after);
        }
    }

    #[test]
    fn strategy_reservation_inside_pool_is_not_a_second_claim() {
        let order=Debit{id:"s-20",owner:Owner::Strategy("s"),worst:20};
        let proof=Coverage{cut:cash().cut,id:order.id,reflected:20};
        for balance in [Balance::Gross(100),
            Balance::Net{total:100,free:80,coverage:&[proof],residual_disjoint:false}] {
            assert_eq!(personal_capacity(&Input{balance,debits:&[order],..cash()},101),Ok(70));
        }
    }

    #[test]
    fn external_inventory_shortfall_and_buying_power_are_distinct() {
        let mut g=inv::InventoryGuard::restore("account",4,&[]).unwrap();
        let fills: &'static std::collections::BTreeSet<String> =
            Box::leak(Box::new(std::collections::BTreeSet::new()));
        let cut=inv::Cut{domain:"account",asset:"A/YES",epoch:4,generation:8,sample:11,
                         start_sequence:5,asset_version:5,account:"acct",own_fills:fills,origin:None,
                         observed_ns:100,expires_ns:120};
        let now=inv::Current{generation:8,economic_sequence:5,asset_version:5,now_ns:101};
        assert_eq!(g.observe(cut,now,inv::Inventory::Pending),inv::Update::Pending);
        let fact=inv::Inventory::Reconciled{owned:6,venue_total:4};
        let inv::Update::Persist(gap)=g.observe(inv::Cut{sample:12,..cut},now,fact)
            else { panic!("must persist gap") };
        assert_eq!(gap.missing(),Some(2));
        // A strategy trying to restore the old target also depends on A/YES.
        assert_eq!(g.veto("account",inv::Check::Trade(&["pUSD","A/YES"])),Some(inv::Block::Attribution));
        assert_eq!(g.veto("account",inv::Check::Trade(&["pUSD","B/YES"])),None);
        let ext=Debit{id:"foreign-buy",owner:Owner::External,worst:14_07000000};
        let input=Input{balance:Balance::Gross(100_00000000),debits:&[ext],limits:&[],pools:&[],..cash()};
        assert_eq!(personal_capacity(&input,101),Ok(85_93000000));
        assert_eq!(personal_capacity(&input,120),Err(Error::Stale));
    }
}
