"""Replay vs isolated Paper parity. Uses local throwaway postgres and synthetic data only."""
import argparse, json, os, secrets, subprocess, sys, time, tempfile, runpy
from pathlib import Path
from decimal import Decimal

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT/'examples/custom-strategy'))
import run as demo
sys.path.insert(0, str(ROOT/'mcp'))
from product_probe import setup, save, address, EXE

cli = runpy.run_path(str(ROOT/'release/runtime/Myrmeon.py'))
def read(path):
    # A concurrent Windows snapshot replacement can retire a file mid-open.
    for attempt in range(6):
        try:
            return json.loads(path.read_bytes())
        except (PermissionError,FileNotFoundError):
            if attempt==5 or path.name not in ('service-status.json','supervisor-report.json','worker-state.json'):
                raise
            time.sleep(.01)

def verify_flat_account(out, cash):
    """Require a post-exit Worker observation in addition to the Service and fill tape."""
    end = time.monotonic() + 3
    while True:
        account = read(out/'worker-state.json')['account']
        if Decimal(account['cash_free']) == cash and all(
                Decimal(account[k]) == 0 for k in ('position','projected_position','base_free')):
            return
        if time.monotonic() >= end:
            raise AssertionError((account, cash))
        time.sleep(.05)

def fixture(args, product, rules):
    pred = product == "PREDICTION_CLAIM"
    perp = product == "PERP"
    quote='pUSD' if pred else 'USDT'
    if pred:
        market=read(ROOT/'examples/manual-live/polymarket-single.synthetic.json')['execution']['market']
        claim=json.loads(subprocess.check_output([args.bin_dir/('myrmeon-reader'+EXE),'--polymarket-claims'],input=json.dumps([market]).encode()))[0]['outcomes'][0]
        base=claim['instrument']
        scope=dict(venue='polymarket',instrument=base,product=product)
        binding=next(b for b in claim['source_bindings'] if b['channel']=='BOOK_DELTA')
        # Use identical entry, exit and size parameters across all three routes.
        entry, exit_price, size = '0.39', '0.60', '5'
        if rules[0]['action']['kind']=='CUSTOM_STRATEGY':
            values=rules[0]['action']['inputs']
            values.update(entry=demo.constant(entry),exit=demo.constant(exit_price),size=demo.constant(size))
        else:
            rules[0]['when']['items'][0]['right']=demo.constant(entry)
            rules[1]['when']['right']=demo.constant(exit_price)
            rules[0]['action']['quantity']=demo.constant(size)
    else:
        base='BTC'
        scope=dict(venue='binance-usdm' if perp else 'binance-spot',instrument='BTCUSDT',product=product)
        binding=cli['binding'](scope,'perp-book' if perp else 'spot-book','BOOK_DELTA','binance-usdm-perp-wire/1' if perp else 'binance-spot-wire/1',['bids','asks'],'data:controlled:read')
    return scope,binding,base,quote,(market,claim) if pred else None

def px(n):
    return str(Decimal(n)/100)

def write_feed(out,product,prediction,period_ms,lead=0,tail=0):
    perp = product=="PERP"
    bids = (45,39,38,45,60,61) if prediction else demo.BIDS
    if prediction:
        market,claim=prediction
    bids=(bids[0],)*lead+bids+(bids[-1],)*tail
    start_ts=time.time_ns()//1000000
    if not prediction:
        last=bids[0]
        with (out/'wire.jsonl').open('w') as stream:
            print(json.dumps(dict(lastUpdateId=100,bids=[[str(last),'10'],['90','10']],asks=[[str(last+1),'10'],['110','10']])),file=stream)
            for i,bid in enumerate(bids,1):
                b=[[str(last),'0']] if last!=bid else []
                a=[[str(last+1),'0']] if last!=bid else []
                print(json.dumps(dict(e='depthUpdate',E=start_ts+i*period_ms,s='BTCUSDT',U=100 if perp and i==1 else 100+i,u=100+i,**(dict(pu=99+i,T=start_ts+i*period_ms) if perp else {}),
                    b=b+[[str(bid),'10']],a=a+[[str(bid+1),'10']])),file=stream)
                last=bid
    else:
        last=bids[0]
        with (out/'wire.jsonl').open('w') as stream:
            for i,bid in enumerate((last,*bids)):
                at=(start_ts+period_ms*i)*1000000
                message=dict(market=market['conditionId'],timestamp=str(at//1000000))
                asset=claim['asset_id']
                if i==0:
                    message.update(event_type='book',asset_id=asset,bids=[dict(price=px(last),size='10'),dict(price='0.1',size='10')],asks=[dict(price=px(last+1),size='10'),dict(price='0.9',size='10')])
                else:
                    updates=[]
                    for side,offset in [('BUY',0),('SELL',1)]:
                        if last!=bid:updates.append(dict(asset_id=asset,side=side,price=px(last+offset),size='0'))
                        updates.append(dict(asset_id=asset,side=side,price=px(bid+offset),size='10'))
                    message.update(event_type='price_change',price_changes=updates)
                print(json.dumps(dict(received_at_ns=at,available_at_ns=at,text=json.dumps(message))),file=stream)
                last=bid

def protection_trace(args, work, uid):
    pg=read(work/"pg.json")["pg"]
    query="""SELECT payload FROM myrmeon_journal.journal_events
             WHERE stream_id = :'stream' AND payload::text LIKE '%protect-position/%'
             ORDER BY epoch,sequence;"""
    rows=subprocess.check_output([args.pg_bin/("psql"+EXE),"-XAtw","-v","ON_ERROR_STOP=1","-v","stream=domain:"+uid,
        "-h",pg["host"],"-U",pg["user"],"-p",str(pg["port"]),"-d",pg["database"]],
        env=dict(os.environ,PGPASSWORD=pg["password"]),input=query.encode(),timeout=10)
    def snapshots(v):
        if isinstance(v,dict):
            if "snapshot" in v and "order" in v and "digest" in v:
                yield v["snapshot"]
            for value in v.values():
                yield from snapshots(value)
        elif isinstance(v,list):
            for item in v:
                yield from snapshots(item)
    records=[snap for row in rows.splitlines() for snap in snapshots(json.loads(row))]
    assert records and records[0]["pending"]["sent"]=="1" and not records[0]["pending"]["stop"],records
    assert records[-1]["pending"] is None and records[-1]["take"]=="1",records
    assert len({r["identity"] for r in records})==1 and records[-1]["link"]=="OUO"
    print("Verified PostgreSQL protection reservation and terminal TAKE",flush=True)

def parity(args, work, tag, rules, product):
    tag=product+'-'+tag
    scope,binding,base,quote,prediction=fixture(args,product,rules)
    pred,perp=bool(prediction), product=="PERP"
    if pred:market,claim=prediction
    margin=dict(initial_margin_bps=2000,maintenance_margin_bps=500)
    bids=(45,39,38,45,60,61)
    out, uid, _ = setup(argparse.Namespace(out=work/tag, pg_config=work/'pg.json'))
    replay=args.bin_dir/('myrmeon-replay'+EXE)
    demo.write_book(out)
    cfg=out/'replay.json'
    report=out/'report.json'
    demo.write_config(cfg, rules)
    common=dict(base=base,quote=quote,fee_bps=100 if pred else 10,balances={quote:'500',base:'0'},
                allocations=[dict(strategy='s',asset=quote,amount='500')])
    if perp:common['perp']=margin
    conf=dict(read(cfg),**common,product=product)
    conf['domain']['instrument']=scope['instrument']
    conf['source_bindings'][0].update(product=product,instrument=scope['instrument'])
    conf['strategy']['authorized_capabilities']=['READ_MARKET',('PREDICTION' if pred else product)+'_IOC']
    if pred:
        with (out/'book.jsonl').open('w') as stream:
            for i,bid in enumerate(bids):
                print(json.dumps(dict(ts_ns=100+10*i,bids=[dict(price=px(bid),qty='10')],asks=[dict(price=px(bid+1),qty='10')])),file=stream)
    save(cfg,conf)
    if tag.endswith('-python'):
        demo.run_replay(replay,cfg,report,name=demo.NAME,version=demo.VERSION,on_event=demo.on_event)
    elif tag.endswith('-process'):
        subprocess.run([replay,'--strategy-profile','--config',cfg,'--out',report],check=True,
                       env=dict(os.environ,MYRMEON_PAPER_CALLBACK_ROOT=str(work)),timeout=30)
    else:
        subprocess.run([replay,'--config',cfg,'--out',report],check=True,stdout=subprocess.DEVNULL,timeout=30)
    expected=read(report)
    assert expected['deterministic'] and expected['outcome']['status']=='COMPLETE'
    assert expected['fills']==2,expected['orders_log']
    service=read(out/'service.json')
    service.pop('strategy_management')
    service.update(common)
    service['domain'].update(scope)
    service['limits']['price_band_bps']=10000
    service['market_sources']=[dict(scope,authorized_scope=binding['authorized_scope'])]
    venue=read(out/'venue.json')
    venue.update(**scope,base=base,quote=quote,fee_bps=common['fee_bps'])
    save(out/'venue.json',venue)
    service['capital']['cap']='500'
    plan=cli['compose']('s',scope,binding,rules)
    result=json.loads(subprocess.check_output([replay,'--research'], input=json.dumps(dict(plan,action='compose')).encode()))
    req=result['request']
    manifest=req['manifest']
    assert result['ok'] and 'PAPER' in manifest['mode_compat'],result
    digest = next(v['sha256'] for v in result['validation']['digests']['values'] if v['name']=='manifest')
    service["execution_authorizations"]=[dict(schema="myrmeon-strategy-execution-authorization/1",authorization_ref="paper-test",strategy_id="s",strategy_version="v1",manifest_digest=digest,max_order_deadline_ns=2000000000,auth_generation=1)]
    save(out/'service.json',service)
    worker=dict(scope,strategy_id='s',service_addr=service['bind'],boot_file=service['boot_file'],token=service['token'],
        logical_run=uid,mode='PAPER',manifest=manifest,program=req['program'],engine='component-plan',
        decision_triggers=['BOOK_DELTA'],source_bindings=manifest['source_bindings'],component_plan=manifest['calculation_plan'],
        state_path=str(out/'worker-state.json'),log_path=str(out/'worker.jsonl'),ready_file=str(out/'worker-ready.json'))
    save(out/'worker.json',worker)
    reader=dict(read(out/'reader.json'),interval_ms=500,publish_depth=2,venue=scope['venue'],instrument=scope['instrument'])
    if perp:reader.update(wire_protocol='binance-usdm-perp')
    if pred:reader.update(wire_protocol='polymarket',polymarket_market=market,authorized_scope=binding['authorized_scope'])
    save(out/'reader.json',reader)
    procs={}
    def start(name,exe):
        with (out/(name+'.log')).open('wb') as log:
            proc=subprocess.Popen([args.bin_dir/('myrmeon-'+exe+EXE),'--config',out/(name+'.json')],stdout=log,stderr=log,
                env=dict(os.environ,MYRMEON_PAPER_CALLBACK_ROOT=str(work)))
        procs[name]=proc
        until(lambda:(out/(name+'-ready.json')).exists())
    def until(fn):
        end=time.monotonic()+10
        while not fn():
            if time.monotonic()>end or any(p.poll() not in [None,0] for p in procs.values()):
                for name in procs:
                    print(name,(out/(name+'.log')).read_bytes()[-450:])
                for file in ['worker.jsonl','service-status.json','venue-tape.jsonl']:
                    if (out/file).exists():print(file,(out/file).read_bytes()[-550:])
                raise RuntimeError('Paper process failed')
            time.sleep(.05)
    try:
        start('venue','sim-venue')
        start('journal','journal')
        start('service','trading-service')
        start('worker','strategy-worker')
        write_feed(out,product,prediction,500)
        start('reader','reader')
        until(lambda:read(out/'service-status.json')['fills']==1)
        first=read(out/'service-status.json')['responsibilities']
        assert len(first['positions'])==1 and first['positions'][0]['quantity']==('5' if pred else '1'),first
        until(lambda:procs['reader'].poll()==0)
        def done():
            status=read(out/'service-status.json')
            r=status['responsibilities']
            return status['fills']==2 and r['position_count']==0 and not r['reserved'] and r['journal_durable']==r['economic_sequence']
        until(done)
        status=read(out/'service-status.json')
        assert status['mode']=='PAPER' and status['open_orders']==0 and status['gateway_sent']==2,status
        actual=[json.loads(line)['payload'] for line in (out/'venue-tape.jsonl').read_bytes().splitlines()]
        def fills(rows):
            return [tuple(row[k] for k in ('side','qty','price','fee','fee_asset')) for row in rows]
        assert fills(actual)==fills(expected['fills_log'])==([('BUY','5','0.4','0.012','pUSD'),('SELL','5','0.6','0.012','pUSD')] if pred else [('BUY','1','101','0.101','USDT'),('SELL','1','105','0.105','USDT')]),actual
        cash=Decimal(500)
        for item in actual:
            cash+=Decimal(item['price'])*Decimal(item['qty'])*(1 if item['side']=='SELL' else -1)-Decimal(item['fee'])
        assert Decimal(demo.balances(expected)[quote])==cash and demo.balances(expected).get(base,'0')=='0'
        verify_flat_account(out,cash)
        if tag.endswith("-protect"):
            protection_trace(args,work,uid)
        print(tag,'PASS',fills(actual),cash,flush=True)
    finally:
        for p in reversed(list(procs.values())):
            if p.poll() is None:p.terminate()
            p.wait(timeout=5)
    if tag.endswith("-protect") and args.recovery_tests:
        # Start an independent native test process with the archived Paper
        # stream after terminating all writers. Keep the oracle independent
        # of the native ledger and use only the isolated cluster above.
        (out/"configs").mkdir()
        service["recovery"].update(pg=read(work/"pg.json")["pg"],venue_tape=str(out/"venue-tape.jsonl"))
        save(out/"configs/service.json",service)
        # settle_sell_net books exit proceeds less FIFO principal. The
        # entry fee is already paid in cash and is separate in this field.
        entry_fee, exit_fee = Decimal("0.101"), Decimal("0.105")
        closed_lot = Decimal(105) - exit_fee - Decimal(101)
        assert Decimal(500) + closed_lot - entry_fee == cash == Decimal("503.794")
        save(out/"verified.json",dict(journal_events=int(status["responsibilities"]["journal_durable"]),
             orders=2,settled_base="0",settled_quote=str(cash),quote_fees=str(entry_fee+exit_fee),
             realized_pnl=str(closed_lot),fifo_lots=[]))
        test="service::i05_merge_tests::current_joint_pg_and_venue_restore_agrees_with_independent_fifo_at_every_open_lot"
        result=subprocess.run([args.recovery_tests,"--ignored","--exact",test,"--nocapture"],
            env=dict(os.environ,MYRMEON_TEST_PG_PORT="55436",MYRMEON_C4_JOINT_RUN=str(out)),
            stdout=subprocess.PIPE,stderr=subprocess.STDOUT,text=True,timeout=30)
        print(result.stdout,flush=True)
        assert result.returncode==0 and "1 passed" in result.stdout

def main():
    if not __debug__:
        raise SystemExit('Run without -O. This fixture requires assertions.')
    parser=argparse.ArgumentParser()
    parser.add_argument('--bin-dir',required=True,type=Path)
    parser.add_argument('--pg-bin',required=True,type=Path)
    parser.add_argument('--rust-process',type=Path)
    parser.add_argument('--recovery-tests',type=Path,help='Optional native runtime lib test binary. Requires free loopback port 55436.')
    args=parser.parse_args()
    with tempfile.TemporaryDirectory(prefix='strategy-parity-') as tmp:
        work=Path(tmp)
        stage=runpy.run_path(str(ROOT/'tools/research/prepare_paper_callback.py'))['prepare']
        callback=ROOT/'examples/custom-strategy/inventory_target.py'
        prepared=stage(work,callback)
        if args.rust_process:
            process=stage(work,args.rust_process,language="RUST_PROCESS")
        digest=demo.source_sha256(demo.on_event)
        assert prepared['source_sha256']==digest and stage(work,callback)==prepared
        port=55436 if args.recovery_tests else int(address().split(':')[1])
        pg=dict(host='127.0.0.1',port=port,user='parity',password=secrets.token_hex(24),database='postgres')
        save(work/'pg.json',dict(pg=pg))
        (work/'pw').write_text(pg['password']+'\n')
        def cmd(name,*params):
            return subprocess.run([args.pg_bin/(name+EXE),*params],check=True,timeout=45,stdout=subprocess.DEVNULL)
        cmd('initdb','-U','parity','--pwfile',work/'pw','-A','scram-sha-256','-D',work/'db','--no-sync','--locale=C','-E','UTF8')
        cmd('pg_ctl','-D',work/'db','-l',work/'server.log','-o',f'-h 127.0.0.1 -p {port}','-w','start')
        try:
            protect=[demo.declarative_rules()[0],dict(id="guard",when=dict(kind="ALWAYS"),
                action=dict(kind="PROTECT_POSITION_IOC",stop=demo.constant(95),take=demo.constant(105),price_offset_bps=0))]
            parity(args,work,'protect',protect,'SPOT')
            for prod in ('PERP','PREDICTION_CLAIM','SPOT'):
                parity(args,work,'graph',demo.declarative_rules(),prod)
                parity(args,work,'rust',demo.custom_rules('RUST',demo.rust_hash(args.bin_dir/('myrmeon-replay'+EXE))),prod)
                parity(args,work,'python',demo.custom_rules('PYTHON',digest),prod)
                if args.rust_process:
                    parity(args,work,'process',demo.custom_rules('RUST_PROCESS',process['source_sha256']),prod)
        finally:
            cmd('pg_ctl','-D',work/'db','-m','fast','-w','stop')

if __name__=='__main__':
    main()
