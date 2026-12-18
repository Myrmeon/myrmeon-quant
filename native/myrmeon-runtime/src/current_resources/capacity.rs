//! Per-asset ceiling for a NEW personal order, in existing fixed-point atoms.
//! Cold projection only, once per asset on the single writer for each coherent
//! input revision. Never call in Gateway: publish immutable versioned limits
//! and retain its separate own-reservation exclusion. No balance mutation or
//! authority creation. Free-only evidence never proves inventory or resolves
//! an ownership shortage. Caller must attest complete, nonoverlapping debits.
use std::collections::BTreeMap;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Owner<'a> {
    Personal,
    Strategy(&'a str),
    External,
}

#[derive(Clone, Copy, Debug)]
pub struct Debit<'a> {
    /// Canonical obligation ID after reconciling local and venue aliases.
    pub id: &'a str,
    pub owner: Owner<'a>,
    /// Remaining worst debit including fees. Do not include settled costs.
    pub worst: i128,
}

#[derive(Clone, Copy, Debug)]
pub struct Pool<'a> {
    pub strategy: &'a str,
    /// Currently exclusive units of this asset INCLUDING open strategy holds.
    /// Do not use an initial grant, or a free-only balance, as this value.
    pub remaining: i128,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Cut<'a> {
    /// Stable funding domain, asset and writer generation, scoped by the caller.
    pub scope: &'a str,
    pub sample: u64,
}

#[derive(Clone, Copy, Debug)]
pub struct Coverage<'a> {
    pub cut: Cut<'a>,
    pub id: &'a str,
    /// Debit already netted by venue. Explicit zero means proven unreflected.
    pub reflected: i128,
}

#[derive(Clone, Copy, Debug)]
pub enum Balance<'a> {
    /// Full amount before any of the supplied debits.
    Gross(i128),
    /// Any unmatched venue lock is already out of free. Permit it only with
    /// independent proof it cannot overlap these debits or exclusive pools.
    Net { total: i128, free: i128, coverage: &'a [Coverage<'a>], residual_disjoint: bool },
    /// Certified available amount only. Every debit still needs explicit
    /// coverage, including zero. No inference of total or lock is permitted.
    FreeOnly { free: i128, coverage: &'a [Coverage<'a>] },
    Unknown,
}

#[derive(Clone, Copy, Debug)]
pub enum Limit {
    Unconfigured,
    /// Amount available for this order. A verified per-order cap, or an
    /// already-net personal free budget. Neither is charged for open holds again.
    Available(i128),
    /// Explicit cap on aggregate personal in-flight debits.
    PersonalInFlight(i128),
    Unknown,
}

pub struct Input<'a> {
    pub cut: Cut<'a>,
    pub observed_ns: u64,
    pub valid_until_ns: u64,
    pub balance: Balance<'a>,
    pub debits: &'a [Debit<'a>],
    pub pools: &'a [Pool<'a>],
    /// No implicit personal budget. Apply all known limits by intersection.
    pub limits: &'a [Limit],
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    Stale, Unknown, InvalidAmount, Identity, Coverage, Strategy, Overflow,
}

fn nonnegative(n: i128) -> Result<i128, Error> {
    if n < 0 { Err(Error::InvalidAmount) } else { Ok(n) }
}
fn add(a: i128, b: i128) -> Result<i128, Error> {
    a.checked_add(b).ok_or(Error::Overflow)
}

/// Compute once per coherent input change. Cache only under the corresponding
/// economic revision and expiry. Missing or inconsistent proof blocks this
/// asset. Never reinterpret Err as an absent policy or unlimited capacity.
pub fn personal_capacity(input: &Input<'_>, now_ns: u64) -> Result<i128, Error> {
    if now_ns < input.observed_ns || now_ns >= input.valid_until_ns {
        return Err(Error::Stale);
    }
    if input.cut.scope.is_empty() { return Err(Error::Identity); }
    let mut covered = BTreeMap::new();
    let (free, net) = match input.balance {
        Balance::Unknown => return Err(Error::Unknown),
        Balance::Gross(n) => (nonnegative(n)?, false),
        Balance::Net { free, coverage, .. } | Balance::FreeOnly { free, coverage } => {
            nonnegative(free)?;
            let mut sum = 0;
            for proof in coverage {
                if proof.cut != input.cut || proof.id.is_empty() ||
                    covered.insert(proof.id, nonnegative(proof.reflected)?).is_some() {
                    return Err(Error::Identity);
                }
                sum = add(sum, proof.reflected)?;
            }
            if let Balance::Net { total, residual_disjoint, .. } = input.balance {
                let lock = nonnegative(total)? - free;
                if sum > lock || (sum < lock && !residual_disjoint) {
                    return Err(Error::Coverage);
                }
            }
            (free, true)
        }
    };
    let mut exclusive = BTreeMap::new();
    for pool in input.pools {
        if pool.strategy.is_empty() ||
            exclusive.insert(pool.strategy, nonnegative(pool.remaining)?).is_some() {
            return Err(Error::Identity);
        }
    }
    let mut seen = std::collections::BTreeSet::new();
    let mut personal = 0;
    let mut outstanding = 0;
    for debit in input.debits {
        if debit.id.is_empty() || !seen.insert(debit.id) { return Err(Error::Identity); }
        let worst = nonnegative(debit.worst)?;
        let reflected = if net {
            covered.remove(debit.id).ok_or(Error::Coverage)?
        } else { 0 };
        if reflected > worst { return Err(Error::Coverage); }
        outstanding = add(outstanding, worst - reflected)?;
        match debit.owner {
            Owner::Strategy(id) => {
                let room = exclusive.get_mut(id).ok_or(Error::Strategy)?;
                if worst > *room { return Err(Error::Strategy); }
                // The entire hold (netted AND unreflected) is already accounted for.
                *room -= worst;
            }
            Owner::Personal => personal = add(personal, worst)?,
            Owner::External => {}
        }
    }
    if !covered.is_empty() { return Err(Error::Coverage); }
    for unused in exclusive.into_values() { outstanding = add(outstanding, unused)?; }
    let mut capacity = (free - outstanding).max(0);
    for limit in input.limits {
        capacity = capacity.min(match *limit {
            Limit::Unconfigured => continue,
            Limit::Unknown => return Err(Error::Unknown),
            Limit::Available(n) => nonnegative(n)?,
            Limit::PersonalInFlight(n) => (nonnegative(n)? - personal).max(0),
        });
    }
    Ok(capacity)
}

#[cfg(test)]
mod tests {
    use super::*;
    const CUT: Cut = Cut { scope: "test/account/pUSD/epoch-1", sample: 3 };
    const BUY: Debit = Debit { id: "user-1", owner: Owner::Personal, worst: 80 };
    const STRAT: Debit = Debit { id: "s-1", owner: Owner::Strategy("s"), worst: 10 };
    const POOL: Pool = Pool { strategy: "s", remaining: 30 };

    fn input() -> Input<'static> {
        Input { cut: CUT, observed_ns: 10, valid_until_ns: 20, balance: Balance::Gross(150),
                debits: &[BUY], pools: &[POOL], limits: &[] }
    }
    fn proof(id: &'static str, reflected: i128) -> Coverage<'static> {
        Coverage { cut: CUT, id, reflected }
    }
    fn net(free: i128, coverage: &[Coverage<'_>]) -> Result<i128, Error> {
        personal_capacity(&Input { balance: Balance::Net {total:150,free,coverage,residual_disjoint:false},
                                   debits: &[BUY,STRAT], ..input() }, 15)
    }
    #[test]
    fn a2_no_implicit_cap_and_no_double_deduction() {
        assert_eq!(personal_capacity(&Input {debits:&[],..input()}, 10), Ok(120));
        assert_eq!(personal_capacity(&input(), 10), Ok(40));
        assert_eq!(personal_capacity(&Input {debits:&[BUY,STRAT],..input()}, 10), Ok(40));
        for a in [0, 25, 80] {
            for b in [0, 4, 10] {
                assert_eq!(net(150-a-b,&[proof(BUY.id,a),proof(STRAT.id,b)]), Ok(40));
            }
        }
    }
    #[test]
    fn external_and_personal_limits_are_independent() {
        let external = Debit {id:"ext",owner:Owner::External,worst:10};
        let rows = [BUY,STRAT,external];
        let case = Input {debits:&rows,..input()};
        assert_eq!(personal_capacity(&case,11),Ok(30));
        let coverage=[proof("ext",10),proof(BUY.id,80),proof(STRAT.id,0)];
        assert_eq!(personal_capacity(&Input {
            balance:Balance::Net {total:150,free:60,coverage:&coverage,residual_disjoint:false},..case},11), Ok(30));
        let cap = |limit| personal_capacity(&Input{limits:&[Limit::Unconfigured,limit],..input()},11);
        assert_eq!(cap(Limit::Available(100)),Ok(40));
        assert_eq!(cap(Limit::Available(16)),Ok(16));
        assert_eq!(cap(Limit::Available(0)),Ok(0));
        assert_eq!(cap(Limit::PersonalInFlight(100)),Ok(20));
        assert_eq!(cap(Limit::Unknown),Err(Error::Unknown));
    }
    #[test]
    fn free_only_and_proven_disjoint_extra_lock() {
        let c = [proof(BUY.id,60),proof(STRAT.id,10)];
        let calc = |balance| personal_capacity(&Input {balance,debits:&[BUY,STRAT],..input()},11);
        assert_eq!(calc(Balance::FreeOnly{free:70,coverage:&c}),Ok(30));
        assert_eq!(calc(Balance::FreeOnly{free:70,coverage:&c[..1]}),Err(Error::Coverage));
        assert_eq!(calc(Balance::Net{total:150,free:70,coverage:&c,residual_disjoint:true}),Ok(30));
        assert_eq!(calc(Balance::Net{total:150,free:70,coverage:&c,residual_disjoint:false}),Err(Error::Coverage));
        assert_eq!(calc(Balance::Net{total:150,free:90,coverage:&c,residual_disjoint:true}),Err(Error::Coverage));
    }
    #[test]
    fn partial_proof_requires_exact_coverage_and_scope() {
        assert_eq!(net(70,&[proof(BUY.id,80)]),Err(Error::Coverage));
        assert_eq!(net(70,&[proof(BUY.id,80),proof("other",0)]),Err(Error::Coverage));
        assert_eq!(net(70,&[proof(BUY.id,60),proof(STRAT.id,20)]),Err(Error::Coverage));
        assert_eq!(net(70,&[proof(BUY.id,60),proof(STRAT.id,10)]),Err(Error::Coverage));
        assert_eq!(net(70,&[proof(BUY.id,80),proof(BUY.id,0)]),Err(Error::Identity));
        for cut in [Cut {sample:2,..CUT},Cut {scope:"elsewhere",..CUT}] {
            assert_eq!(net(70,&[Coverage {cut,..proof(BUY.id,80)},proof(STRAT.id,0)]),Err(Error::Identity));
        }
    }
    #[test]
    fn bad_observation_policy_and_identity_do_not_grant_capacity() {
        for now in [9,20,21] { assert_eq!(personal_capacity(&input(),now),Err(Error::Stale)); }
        assert_eq!(personal_capacity(&Input{balance:Balance::Unknown,..input()},11),Err(Error::Unknown));
        assert_eq!(personal_capacity(&Input{debits:&[BUY,BUY],..input()},11),Err(Error::Identity));
        assert_eq!(personal_capacity(&Input{pools:&[POOL,POOL],..input()},11),Err(Error::Identity));
        assert_eq!(personal_capacity(&Input{pools:&[],debits:&[STRAT],..input()},11),Err(Error::Strategy));
        assert_eq!(personal_capacity(&Input{balance:Balance::Gross(-1),..input()},11),Err(Error::InvalidAmount));
        assert_eq!(personal_capacity(&Input{balance:Balance::Gross(2),..input()},11),Ok(0));
        let huge=Debit {worst:i128::MAX,..BUY};
        assert_eq!(personal_capacity(&Input{debits:&[huge],..input()},11),Err(Error::Overflow));
    }
}
