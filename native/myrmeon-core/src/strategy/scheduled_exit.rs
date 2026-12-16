//! Quantity only. The caller still supplies the approved action and a checkpointed clock.
use super::*;
use crate::{
    exit_schedule::{Algorithm, Decision, ExitSchedule, Leg, OrderState},
    fixed::{Bps, Qty, SCALE},
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Slice {
    pub(super) register: String,
    pub(super) source: Json,
    plan: ExitSchedule,
    initial: i128,
    lot: Qty,
    clip: Qty,
}

impl Slice {
    pub(super) fn parse(v: &Json) -> Result<Self> {
        let bad = || EconError::Unsupported("invalid EXIT_SLICE schedule or lot");
        v.config_fields(
            "EXIT_SLICE",
            &[
                "kind",
                "algorithm",
                "start_ns",
                "deadline_ns",
                "interval_ns",
                "initial",
                "lot",
                "clip",
                "register",
            ],
        )?;
        let a = v.get("algorithm").ok_or_else(bad)?;
        let algorithm = match a.str_field("kind")? {
            "TWAP" => {
                a.config_fields("TWAP", &["kind", "slices"])?;
                Algorithm::Twap {
                    slices: a.uint_field("slices")?,
                }
            }
            "VWAP" => {
                a.config_fields("VWAP", &["kind", "profile"])?;
                let rows = a.get("profile").and_then(Json::as_array).ok_or_else(bad)?;
                if rows.len() > 4096 {
                    return Err(bad());
                }
                Algorithm::Vwap {
                    profile: rows
                        .iter()
                        .map(|r| r.as_i64().and_then(|x| x.try_into().ok()).ok_or_else(bad))
                        .collect::<Result<_>>()?,
                }
            }
            "ICEBERG" => {
                a.config_fields("ICEBERG", &["kind"])?;
                Algorithm::Iceberg
            }
            _ => return Err(bad()),
        };
        let plan = ExitSchedule {
            algorithm,
            start_ns: v.uint_field("start_ns")?,
            deadline_ns: v.uint_field("deadline_ns")?,
            interval_ns: v.uint_field("interval_ns")?,
            max_lead: Bps::new(10000)?,
        };
        let initial = Cash::parse(v.str_field("initial")?)?.raw();
        let lot = Qty::parse(v.str_field("lot")?)?;
        let clip = Qty::parse(v.str_field("clip")?)?;
        let register = v.str_field("register")?.to_owned();
        if plan.start_ns < 10 || plan.deadline_ns > i64::MAX as u64 || register.is_empty() {
            return Err(bad());
        }
        plan.decide(
            plan.start_ns,
            &[Leg {
                key: "scope",
                initial,
                current: initial,
                free: Qty::ZERO,
                lot,
                clip,
                orders: OrderState::Clear,
                last_attempt_ns: None,
            }],
        )?;
        Ok(Self {
            register,
            source: v.clone(),
            plan,
            initial,
            lot,
            clip,
        })
    }
    pub(super) fn quantity(
        &self,
        account: &AccountView,
        product: Product,
        now: i64,
        previous: i128,
    ) -> Option<i128> {
        let current = account.position;
        if current == 0
            || (current < 0 && product != Product::Perpetual)
            || account.projected_position != Some(current)
            || account
                .economic
                .and_then(|e| e.read(EconomicField::GrossOpen))
                != Some(0)
        {
            return Some(0);
        }
        let free = if product == Product::Perpetual {
            current.unsigned_abs()
        } else {
            current
                .unsigned_abs()
                .min(account.base_free.try_into().ok()?)
        };
        // DECISION_TIME_SECONDS stores 10 ns units. Round the last proposal
        // up conservatively, never shortening the requested interval.
        let last = if previous == 0 {
            None
        } else {
            let t = u64::try_from(previous.checked_mul(1_000_000_000 / SCALE)?)
                .ok()?
                .checked_add(9)?;
            if t > now.try_into().ok()? {
                return Some(0);
            }
            Some(t)
        };
        let leg = Leg {
            key: "scope",
            initial: self.initial,
            current,
            free: Qty::from_raw(free.try_into().ok()?),
            lot: self.lot,
            clip: self.clip,
            orders: OrderState::Clear,
            last_attempt_ns: last,
        };
        match self.plan.decide(now.try_into().ok()?, &[leg]).ok()? {
            Decision::Reduce(rows) => Some(i128::from(rows.first()?.qty.raw())),
            _ => Some(0),
        }
    }
}
