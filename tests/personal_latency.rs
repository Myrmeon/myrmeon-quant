// Run against the release core. Each iteration starts with the same empty book.
include!("../native/myrmeon-core/tests/personal_request.rs");

#[test]
fn personal_latency() {
    use myrmeon_core::fixed::{Cash, Price};
    let mut fresh = Vec::new();
    let mut duplicates = Vec::new();
    let owner = common::strategy("desk-tickets");
    let money = Cash::parse("8").unwrap();
    let price = Price::parse("0.5").unwrap();
    let r=request();
    let proof=confirmation(&r);
    let id=r.str_field("request_id").unwrap();
    for n in 0..1050 {
        let (mut core,t,m)=fixture();
        let quote=asset("pUSD");
        core.install_balance(&quote,money).unwrap();
        core.allocate(&owner,&quote,money).unwrap();
        let start=std::time::Instant::now();
        core.submit_personal_request(&r,&proof,&t,&m).unwrap();
        let approved=core.admit_personal_request(id,&owner,1,price,&Default::default(),&t,&m).unwrap();
        let elapsed=start.elapsed().as_nanos();
        assert!(approved.is_some());
        let seq=core.seq();
        let start=std::time::Instant::now();
        core.submit_personal_request(&r,&proof,&t,&m).unwrap();
        let duplicate=start.elapsed().as_nanos();
        assert_eq!(core.seq(),seq);
        assert_eq!(core.orders().count(),1);
        if n>=50 {fresh.push(elapsed);duplicates.push(duplicate);}
    }
    for (name,mut samples) in [("submit_admit",fresh),("duplicate",duplicates)]{
        samples.sort_unstable();
        println!("{name} ns n={} p50={} p95={} p99={} max={}",samples.len(),samples[499],samples[949],samples[989],samples[999]);
    }
}
