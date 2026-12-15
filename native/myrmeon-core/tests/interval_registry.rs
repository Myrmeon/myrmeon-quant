mod common;
use common::*;
use myrmeon_core::{
    core::{EconomicCore, IntervalPair},
    event::DomainEventType,
    ids::{Digest, InstrumentId, Mode, Product, VenueId},
};

fn fixture(mode: Mode) -> myrmeon_core::error::Result<Fixture> {
    let mut f = spot_core();
    let mut cfg = config(Product::PredictionClaim, "first-a");
    cfg.descriptor.venue = VenueId::new("polymarket")?;
    cfg.descriptor.mode = mode;
    cfg.base = asset("first-a");
    cfg.quote = asset("pUSD");
    cfg.descriptor.settlement_assets = ["first-a", "first-b", "next-a", "next-b", "pUSD"]
        .map(asset)
        .into();
    f.core = EconomicCore::new(cfg, f.timeline.clone())?;
    f.core
        .install_spot_instrument(InstrumentId::new("first-b")?, asset("first-b"))?;
    Ok(f)
}
fn opening(mode: Mode, plan: Digest) -> myrmeon_core::error::Result<Fixture> {
    let mut f = fixture(mode)?;
    f.core.prepare_interval_pairs(
        f.strategy.clone(),
        plan,
        vec![IntervalPair {
            condition: "binary".into(),
            assets: ["3".into(), "4".into()],
            instruments: [InstrumentId::new("next-a")?, InstrumentId::new("next-b")?],
            start_ns: 2_000,
            end_ns: 3_000,
        }],
    )?;
    f.logical.ticks_ns = 1_000;
    Ok(f)
}
#[test]
fn only_exact_durable_release_or_verified_replay_opens_both_outcomes() {
    let plan = Digest::of(b"schedule");
    assert!(opening(Mode::Live, plan).is_err());
    let mut f = opening(Mode::LiveControlled, plan).unwrap();
    let left = InstrumentId::new("next-a").unwrap();
    let right = InstrumentId::new("next-b").unwrap();
    let mut early = f.logical.clone();
    early.ticks_ns -= 1;
    assert!(f.core.stage_interval_pair(&early, &f.mono).is_err());
    assert_eq!(f.core.seq(), 0);
    let revision = f.core.financial_revision();
    f.core.stage_interval_pair(&f.logical, &f.mono).unwrap();
    assert!(f.core.stage_interval_pair(&f.logical, &f.mono).is_err());
    let events = f.core.drain_events();
    assert_eq!(events.len(), 1);
    let row = &events[0];
    assert_eq!(row.event_type, DomainEventType::IntervalPairRegistered);
    let mut bad = row.clone();
    bad.event_id = Digest::of(b"unrelated");
    assert!(f.core.acknowledge_interval_pair(&bad).is_err());
    assert!(f.core.instrument_base(&left).is_none() && f.core.instrument_base(&right).is_none());
    assert!(f.core.recovery_image().is_err());
    f.core.acknowledge_interval_pair(row).unwrap();
    assert!(f.core.acknowledge_interval_pair(row).is_err());
    assert_eq!(f.core.financial_revision(), revision);
    let mut replay = opening(Mode::LiveControlled, plan).unwrap().core;
    replay.replay_event(row).unwrap();
    replay.replay_event(row).unwrap();
    for core in [&f.core, &replay] {
        assert_eq!(core.instrument_base(&left), Some(&asset("next-a")));
        assert_eq!(core.instrument_base(&right), Some(&asset("next-b")));
        assert_eq!(core.next_interval_registration(), None);
    }
    let mut wrong = opening(Mode::LiveControlled, Digest::of(b"other"))
        .unwrap()
        .core;
    assert!(wrong.replay_event(row).is_err());
    assert!(wrong.instrument_base(&left).is_none());
}

#[test]
fn rolling_registration_replays_a_commit_even_if_ack_was_lost() {
    for mode in [Mode::LiveControlled, Mode::Live] {
        check_rolling_replay(mode);
    }
}
fn check_rolling_replay(mode: Mode) {
    let opening = || {
        let mut f = fixture(mode).unwrap();
        f.core
            .prepare_rolling_pairs(
                f.strategy.clone(),
                Digest::of(b"rolling"),
                IntervalPair {
                    instruments: ["first-a", "first-b"].map(|id| InstrumentId::new(id).unwrap()),
                    assets: ["1".into(), "2".into()],
                    condition: "initial".into(),
                    start_ns: 1000,
                    end_ns: 2000,
                },
                289000,
            )
            .unwrap();
        f
    };
    let mut f = opening();
    let mut restored = opening().core;
    for i in 1..=288 {
        let pair = IntervalPair {
            condition: format!("window-{i}"),
            start_ns: (i + 1) * 1000,
            end_ns: (i + 2) * 1000,
            instruments: ["a", "b"].map(|s| InstrumentId::new(format!("claim-{i}-{s}")).unwrap()),
            assets: [(i * 2 + 1).to_string(), (i * 2 + 2).to_string()],
        };
        let staged = f
            .core
            .queue_discovered_pair(pair.clone(), format!("proof-{i}"));
        if i == 288 {
            assert!(staged.is_err());
            break;
        }
        staged.unwrap();
        f.logical.ticks_ns = i * 1000;
        f.core.stage_interval_pair(&f.logical, &f.mono).unwrap();
        let event = f.core.drain_events().pop().unwrap();
        assert!(f.core.instrument_base(&pair.instruments[0]).is_none());
        restored.replay_event(&event).unwrap();
        restored.replay_event(&event).unwrap();
        assert_eq!(restored.rolling_proofs().len(), i as usize);
        assert_eq!(restored.rolling_proofs().last().unwrap().0, pair);
        f.core.acknowledge_interval_pair(&event).unwrap();
        assert!(f
            .core
            .queue_discovered_pair(pair, "duplicate".into())
            .is_err());
    }
    assert_eq!(restored.rolling_proofs(), f.core.rolling_proofs());
    assert!(restored.compact_recovery_image().is_err());
    assert!(EconomicCore::from_state_json(&restored.to_state_json()).is_err());
}
