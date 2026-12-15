"""Offline two-window conformance. Usage: series_controlled.py READER_EXE PG_BIN NEW_DIR [--derive | --paired [--reader-eof | --rolling] [--crash | --resume [--auto [--supervised [--worker-only]]] | --before-commit]]."""
from pathlib import Path
import sys,os
from datetime import datetime, timezone
HERE=Path(__file__).resolve().parent
ROOT=Path(__file__).resolve().parents[2]
sys.path.insert(0,str(ROOT/'examples/interval'))

from native_controlled import *
class Books:
    """Local market channel. Assert exact two-asset subscriptions on the wire."""
    def __init__(self):
        self.rows, self.connections = {}, []
    async def serve(self, reader, writer):
        import base64
        try:
            headers=await reader.readuntil(b"\r\n\r\n")
            key=next(s.split(b":",1)[1].strip() for s in headers.splitlines() if s.lower().startswith(b"sec-websocket-key:"))
            accept=base64.b64encode(hashlib.sha1(key+b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11").digest())
            writer.write(b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: "+accept+b"\r\n\r\n")
            await writer.drain()
            h=await reader.readexactly(2)
            assert h[0]==129 and h[1]&128
            n=h[1]&127
            if n==126:n=int.from_bytes(await reader.readexactly(2),'big')
            mask=await reader.readexactly(4)
            req=json.loads(bytes(x^mask[i%4] for i,x in enumerate(await reader.readexactly(n))))
            assets=tuple(req["assets_ids"])
            assert req["type"]=="market" and assets in (("256","257"),("512","513"))
            self.connections.append(assets)
            attempt=self.connections.count(assets)
            if self.inject_disconnects and assets[0]=='256' and attempt==1:
                # TCP stays up and accepts pings without sending any frames.
                await reader.read()
                return
            if self.inject_disconnects and assets[0]=='256' and attempt==2:
                # An increment before a baseline must trigger pair replacement.
                delta=dict(event_type='price_change',timestamp=str(time.time_ns()//1000000),
                           market=self.condition,price_changes=[dict(asset_id='256',price='0.50',side='SELL',size='8')])
                body=json.dumps(delta).encode()
                writer.write(bytes([129,126])+len(body).to_bytes(2,'big')+body)
                await writer.drain()
                await reader.read()
                return
            while not reader.at_eof() and not writer.is_closing():
                # Freeze this controlled quote across the confirmation ticks.
                # A replacement cut during submission must reject the proposal.
                opening = self.openings[assets[0]]
                if opening-80_000_000 <= time.time_ns() < opening+360_000_000:
                    await asyncio.sleep(.01)
                    continue
                if all(a in self.rows for a in assets):
                    for a in assets:
                        row=self.rows[a]
                        row["timestamp"]=str(time.time_ns()//1000000)
                        body=json.dumps(row).encode()
                        writer.write(bytes([129,126])+len(body).to_bytes(2,"big")+body)
                    await writer.drain()
                    if self.inject_disconnects and assets[0]=="256" and attempt==3:
                        # Drop after the initial snapshots. Both books must rewarm
                        # from the replacement subscription before the first tick.
                        await asyncio.sleep(.065)
                        return
                    await asyncio.sleep(.15)
                await asyncio.sleep(.01)
        except (ConnectionError,asyncio.IncompleteReadError):
            pass
        finally:
            writer.close()

class Local(Children):
    def start(self,role,cmd,payload=None):
        if role=='peer':cmd=[sys.executable,HERE/'series_peer.py',self.run]
        super().start(role,cmd,payload)
async def test(root,db,doc):
    worker_only='--worker-only' in sys.argv
    supervised='--supervised' in sys.argv
    if supervised and os.name!='nt':
        raise RuntimeError("The supervised crash fixture requires Windows process-tree cleanup")
    folder,uid,_=setup(SimpleNamespace(out=root/'lane',pg_config=root/'test.json'))
    children=Local(folder)
    cfg=load(folder/'service.json')
    cfg.pop("strategy_management")
    def status():
        # The asynchronous status writer may have just truncated the snapshot.
        for i in range(30):
            try: return load(folder/"service-status.json")
            except (json.JSONDecodeError,PermissionError):
                if i==29: raise
                time.sleep(.005)
    markets=[dict(reader.market,id=str(i+10),conditionId=f"0x{a:064x}",positionIds=[str(a),str(a+1)]) for i,a in enumerate([256,512])]
    auto = '--auto' in sys.argv
    if auto:
        books=Books()
        books.inject_disconnects=not worker_only
        server=await asyncio.start_server(books.serve,'127.0.0.1',0)
        cfg.update(execution_risk=dict(account_watch=True,refresh_ms=5000,valid_ms=15000),series_reader='PUBLIC_READ_ONLY',controlled_reader_ws='ws://127.0.0.1:'+str(server.sockets[0].getsockname()[1]))
    crash = '--crash' in sys.argv
    paired = '--paired' in sys.argv
    eof = '--reader-eof' in sys.argv
    if eof: assert paired and '--rolling' not in sys.argv
    resume = '--resume' in sys.argv
    rolling = '--rolling' in sys.argv
    interrupt_commit = '--before-commit' in sys.argv
    period=9 if resume else 3
    if resume:
        cfg['recovery'].update(interval_resume='CONTROLLED_NEXT_WINDOW',
            venue_tape=str(folder/'peer-tape'),account_witness=str(folder/'peer-account.json'))
    if crash or resume:
        assert paired
        cfg['recovery']['pg']=load(root/'test.json')['pg']
    all_claims=json.loads(subprocess.check_output([account.binary,'--polymarket-claims'],input=json.dumps(markets).encode()))
    claims=[c['outcomes'][i if paired else 0] for i,c in enumerate(all_claims)]
    expected_assets=['256','513' if paired else '512']
    names=[c['instrument'] for c in claims]
    strategy='research-spot'
    cash="10.7"
    inst=names[0]
    pm=dict(venue='polymarket',product='PREDICTION_CLAIM',instrument=inst)
    cfg['domain'].update(pm,spot_instruments=[dict(instrument=names[1],base=names[1],quote="pUSD",strategies=[strategy])])
    cfg["capital"]["cap"]=cash
    cfg["limits"]["price_band_bps"]=10000
    derive = paired or '--derive' in sys.argv
    tifs=['FAK','FAK' if derive else 'FOK']
    save(folder/'peer.json',dict(case="dual",watch=auto,hold_response_for=expected_assets[-1] if crash else None,version='v2',negative_risk=False,managed_credentials=True,assets=[
        dict(tif=t,asset_id=c['asset_id'],condition=m['conditionId']) for t,c,m in zip(tifs,claims,markets)]))
    def events():
        with closing(db.cursor()) as cur:
            cur.execute("SELECT payload FROM myrmeon_journal.journal_events WHERE stream_id=%s ORDER BY epoch,sequence",("domain:"+uid,))
            return [r[0] for r in cur.fetchall()]
    def start(role,exe):
        children.start(role,[binary(exe),"--config",folder/(role+".json")])
    def witness():
        rows=read_lines(folder/"peer.jsonl")
        assert not any("error" in r for r in rows),[r for r in rows if "error" in r]
        return rows
    def call(label,obj,flag='--interval-paper-manifest'):
        path=folder/(label+".json")
        save(path,obj)
        return subprocess.run([account.worker,flag,path],env=children.env,capture_output=True,timeout=10)
    try:
        fixture(children,cfg)
        await children.ready("peer")
        addr=load(folder/'peer-ready.json')
        assert all(v.startswith("127.0.0.1:") for v in addr.values())
        cfg["venue"].update(adapter="POLYMARKET_NATIVE_LOOPBACK",addr=addr["clob"],polygon_rpc_addr=addr["polygon"],timeout_ms=30000,reconciliation_poll_ms=100,
            ca_der=str(ROOT/"native/myrmeon-runtime/tests/binance_fixture/ca.der"),
            claims=[dict(market=m,asset_id=c["asset_id"],tick_size="0.01",fee_upper_bps=1000) for m,c in zip(markets,claims)])
        start("journal","journal")
        await children.ready("journal")
        slots=[]
        if auto: books.condition=markets[0]['conditionId']
        begin=(time.time_ns()//10**9+(32 if auto and not worker_only else 12))*10**9
        if auto: books.openings={"256":begin,"512":begin+period*10**9}
        for i,(c,m,t) in enumerate(zip(claims,markets,tifs)):
            reader.claim,reader.market=c,m
            doc["plan"]["sources"]["y"]["binding"]=f"polymarket/PREDICTION_CLAIM/{names[i]}/BOOK"
            spec=pin_for(doc,t)
            spec["plan"]["session"]="s"+str(i)
            at=begin+i*period*10**9
            spec['plan']['clock'].update(start_ns=at,end_ns=at+2_000_000_000)
            slots.append(dict(id="AB"[i],priority=i,max_unhedged="5.5",spec=spec,market=m))
        pin=dict(schema="interval-controlled/2",strategy=strategy,max_loss=cash,slots=slots)
        x=spec["bindings"][0]
        cfg.update(mode=MODE,interval_paper=pin,base=inst,quote="pUSD",fee_bps=1000,order_deadline_ns=DEADLINE,
            balances=dict(dict.fromkeys(names,"0"),pUSD=cash),allocations=[dict(strategy=strategy,asset="pUSD",amount=cash)],
            market_sources=[dict(pm,instrument=n,authorized_scope="data:public:polymarket") for n in names]+[{k:x[k] for k in ("venue","instrument","product","authorized_scope")}])
        worker=dict(mode=MODE,service_addr=cfg["bind"],token=cfg["token"],boot_file=cfg["boot_file"],logical_run=uid,interval_paper=pin,attempt_file=str(folder/"attempt.json"))
        prepared=call("worker",worker)
        assert prepared.returncode==0,prepared.stderr
        manifest=json.loads(prepared.stdout)
        grant=dict(schema="myrmeon-strategy-execution-authorization/1",authorization_ref="fixture-only",strategy_id=strategy,strategy_version=manifest["strategy_version"],
                   manifest_digest=manifest["manifest_digest"],max_order_deadline_ns=DEADLINE,auth_generation=1)
        bad=deepcopy(pin)
        bad['slots'][1]['id']='A'
        dup=call('duplicate',dict(worker,interval_paper=bad))
        assert dup.returncode,dup.stdout
        bad=deepcopy(pin)
        bad['slots'][1]['market']=markets[0]
        foreign=call('mismatch',dict(worker,interval_paper=bad))
        assert foreign.returncode,foreign.stdout
        malformed={}
        for kind in ("same_condition","overlap","after"):
            bad=deepcopy(pin)
            first,second=bad["slots"]
            if kind=="same_condition":
                clock=second["spec"]["plan"]["clock"]
                second.update(market=first["market"],spec=deepcopy(first["spec"]))
                second["spec"]["plan"].update(clock=clock,session="s1")
            if kind=="overlap":
                second["spec"]["plan"]["clock"]["start_ns"]=begin+1_000_000_000
            if kind=="after":
                second["after"]="A"
            denied=call(kind,dict(worker,interval_paper=bad))
            assert denied.returncode and b"distinct, ordered nonoverlapping" in denied.stderr,denied.stderr
            malformed[kind]=denied.stderr.decode()
        cfg.update(execution_authorizations=[grant])
        if derive:
            template = deepcopy(slots[0]['spec'])
            for k in ('schema','market'):
                template.pop(k)
            template['bindings'] = [x]
            template['plan']['sources']['y']['binding'] = '$outcome'
            for key in ('base','interval_paper','execution_authorizations'):
                cfg.pop(key)
            for key in ('instrument','spot_instruments'):
                cfg['domain'].pop(key)
            cfg['venue'].pop('claims')
            cfg['market_sources'] = cfg['market_sources'][-1:]
            cfg['balances'] = {'pUSD':cash}
            cfg['series_authority'] = dict(schema='interval-series-authority/1',
                family='fixture-',series_slug='binary-series',resolution_source='fixture-oracle',outcome='Yes',
                first_ns=begin,period_ns=period*10**9,count=2,expires_at_ns=begin+2*period*10**9,
                max_spend_pusd=cash,template=template)
            if paired:
                # Both directions receive valid books. Only the cheaper side
                # passes the synthetic quote filter, reversing in period two.
                template['plan']['nodes'].extend([
                    dict(id='affordable',op='le',args=['y','cap']),
                    dict(id='selected',op='and',args=['signal','affordable'])])
                template['plan']['actions'][0]['condition']='selected'
                cfg['series_authority'].update(schema='interval-series-authority/2',
                    alternate=dict(outcome='No',template=deepcopy(template)))
            cfg['controlled_markets']=[]
            for i,m in enumerate(markets):
                at=begin//10**9+period*i
                slug='fixture-'+str(at)
                iso=lambda ts: datetime.fromtimestamp(ts, timezone.utc).isoformat()
                gamma=dict(m,slug=slug,question='fixture',events=[dict(slug=slug,seriesSlug='binary-series')],
                    eventStartTime=iso(at),endDate=iso(at+period),resolutionSource='fixture-oracle',negRisk=False,
                    clobTokenIds=json.dumps(m['positionIds']),feesEnabled=True,feeSchedule=dict(exponent=1,rate=0.1),
                    active=True,closed=False,acceptingOrders=True,enableOrderBook=True,resolutionStatus='active')
                clob=dict(v='v2',c=m['conditionId'],mts=0.01,mos=1,ao=True,fd=dict(r=0.1,e=1,to=True),
                    t=[dict(t=a,o=b) for a,b in zip(m['positionIds'],m['outcomes'])])
                cfg['controlled_markets'].append(json.dumps(dict(gamma=gamma,clob=clob)))
            for key, value in [('series_slug','different'),('resolution_source','other'),('outcome','absent'),('expires_at_ns',begin+1),('max_spend_pusd','11')]:
                outside=deepcopy(cfg)
                outside['series_authority'][key]=value
                refused=call(key,outside,'--interval-series-plan')
                assert refused.returncode, key
                malformed[key]=refused.stderr.decode()
            refused=call('no_fixture_in_live',dict(cfg,mode='LIVE'),'--interval-series-plan')
            assert refused.returncode
            if rolling:
                discovery=folder/'discovery'
                discovery.mkdir()
                opening,future=cfg.pop('controlled_markets')
                (discovery/f'{begin}.json').write_text(opening)
                upcoming=discovery/f'{begin+period*10**9}.json'
                cfg['controlled_discovery']=str(discovery)
                cfg['series_authority']['schema']='interval-series-authority/3'
                assert call('forbid_rolling_live',dict(cfg,mode='LIVE'),'--interval-series-plan').returncode
            proposal=call('derive',cfg,'--interval-series-plan')
            assert proposal.returncode==0, proposal.stderr
            pin=worker['interval_paper']=json.loads(proposal.stdout)['interval_paper']
            slots=pin['slots']
            if rolling:
                assert [s['id'] for s in slots]==['period-0','alternate-0']
                slots=[slots[0]]
            elif paired:
                assert pin['schema']=='interval-controlled/3'
                assert [s['id'] for s in slots]==['period-0','alternate-0','period-1','alternate-1']
                slots=[slots[0], slots[3]]
            assert [s['spec']['market']['conditionId'] for s in slots]==[m['conditionId'] for m in markets[:len(slots)]]
            save(folder/'worker.json',worker)
        save(folder/'service.json',cfg)
        report=folder/'supervisor-report.json'
        def component(role):
            try:
                return load(report)['components'].get(role,{})
            except (FileNotFoundError,PermissionError,json.JSONDecodeError):
                return {}
        if supervised:
            worker['ready_file']=str(folder/'worker-ready.json')
            save(folder/'worker.json',worker)
            sup=dict(load(folder/'control.json'),mode=MODE,scope='polymarket-'+inst,
                work_dir=str(folder),boot_file=cfg['boot_file'],control_addr=cfg['bind'],
                product_lane=True,scenario=[],report_path=str(report),
                auto_restart=dict(components=['service','worker'],max_restarts=3,backoff_ms=1000),
                components={role:dict(program=str(exe),config=str(folder/(role+'.json')),
                    log=str(folder/(role+'.log')),interval_worker=role=='worker')
                    for role,exe in [('service',binary('trading-service')),('worker',account.worker)]})
            save(folder/'supervisor.json',sup)
            start('supervisor','supervisor')
            await until(lambda:component('worker').get('status')=='READY','supervised startup',10)
        else:
            start("service","trading-service")
            await children.ready("service")
        acc,=json.loads(subprocess.check_output([binary("control"),"credentials","status"],env=children.env))["accounts"]
        assert acc["verification"]=="CONTROLLED_ACCOUNT_VERIFIED" and not acc["live_enabled"]
        bad=deepcopy(pin)
        bad["slots"][1]["spec"]["time_in_force"]="FOK" if derive else "FAK"
        wrong=call('wrong',dict(worker,interval_paper=bad),'--interval-paper')
        assert wrong.returncode and b"INTERVAL_INSTALL_DENIED" in wrong.stderr,wrong.stderr
        assert not any('post' in r for r in witness())
        if not supervised:
            if auto: assert not books.connections, "first snapshot must follow Worker installation"
            children.start('worker',[account.worker,"--interval-paper",folder/'worker.json'])
        await until(lambda:b'INTERVAL_READY' in (folder/'worker.log').read_bytes(),'worker ready')
        # The third connection intentionally drops. Its exponential retry
        # takes one second, so begin prewarming before the first grid.
        lead=2.5 if auto else .8
        await asyncio.sleep(max(0,(begin-time.time_ns())/1e9-lead))
        if rolling:
            # This trigger exists only in the disposable fixture cluster. Stall
            # the first approval inside its actual PostgreSQL transaction.
            with closing(db.cursor()) as cur:
                cur.execute("""CREATE FUNCTION hold_approval() RETURNS trigger LANGUAGE plpgsql AS $$
                BEGIN
                  IF NEW.payload::jsonb->>'type' = 'ORDER_INSTALLED' THEN
                    PERFORM pg_advisory_xact_lock(74028);
                  END IF;
                  RETURN NEW;
                END $$""")
                cur.execute("""CREATE TRIGGER hold_first BEFORE INSERT ON myrmeon_journal.journal_events
                               FOR EACH ROW EXECUTE FUNCTION hold_approval()""")
                cur.execute("SELECT pg_advisory_lock(74028)")
        publish(folder,'x',inst)
        start('x','reader')
        for i,(c,m) in enumerate(zip(claims,markets)):
            at=begin+i*period*10**9
            await asyncio.sleep(max(0,(at-time.time_ns())/1e9-lead))
            alias="AB"[i]
            sides = all_claims[i]['outcomes'] if paired else [c]
            for side in sides:
                reader.claim,reader.market=side,m
                publish(folder,'y',side['instrument'])
                tag=alias if side==c else alias+'-other'
                f=load(folder/'y.json')
                wire=folder/(tag+'.wire')
                (folder/'y.wire').rename(wire)
                if side!=c:
                    record=load(wire)
                    book=json.loads(record['text'])
                    book['asks'][0]['price']='0.51'
                    record['text']=json.dumps(book)
                    wire.write_text(json.dumps(record)+'\n')
                f.update(dataset=str(wire),ready_file=str(folder/(tag+'-ready.json')),raw_dir=str(folder/(tag+'-raw')))
                # A finite one-frame replay normally closes immediately. Keep the healthy
                # Reader connected across approval, or deliberately close one leg.
                if paired:
                    f['interval_ms']=20 if eof and side!=c else 4500
                save(folder/(tag+'.json'),f)
                if auto:
                    books.rows[side["asset_id"]]=json.loads(load(wire)["text"])
                else:
                    start(tag,'reader')
            if worker_only and i==1:
                assert status()['send_control']=='AUTHORIZED'
                assert component('service')['pid']==old_pids['service']
                assert not component('service').get('restart_attempts')
            elif auto and i==1:
                await until(lambda:status()['send_control']=='SCOPED_RESTART_AUTHORIZED','fresh books release',4)
            if eof:
                await until(lambda: children.procs['A-other'].poll() is not None, 'opposite Reader EOF', 3)
                await until(lambda: b'INTERVAL_PAIR_NOT_READY' in (folder/'worker.log').read_bytes()
                            or b'INTERVAL_EXECUTION_BOOK_CHANGED' in (folder/'worker.log').read_bytes(), 'paired EOF rejection', 4)
                assert not any('post' in x for x in witness())
                assert not any(x['type']=='ORDER_INSTALLED' for x in events())
                save(folder/'verification.json',dict(reader_eof='opposite',venue_posts=0))
                return
            if rolling and i == 0:
                def waiting():
                    with closing(db.cursor()) as cur:
                        cur.execute("SELECT EXISTS (SELECT FROM pg_locks WHERE locktype='advisory' AND objid=74028 AND NOT granted)")
                        return cur.fetchone()[0]
                await until(waiting, 'uncommitted order approval', lead+3)
                await asyncio.sleep(.10)
                assert waiting()
                assert not any('post' in r for r in witness())
                assert not any(r['type']=='ORDER_INSTALLED' for r in events())
                if interrupt_commit:
                    for role in ('service','worker'):
                        proc=children.procs[role]
                        assert proc.poll() is None
                        proc.kill()
                        proc.wait(timeout=5)
                with closing(db.cursor()) as cur:
                    cur.execute("SELECT pg_advisory_unlock(74028)")
                    assert cur.fetchone()[0]
                if interrupt_commit:
                    await until(lambda:any(r['type']=='ORDER_INSTALLED' for r in events()),'approval committed after exit',4)
                    assert not any('post' in r for r in witness())
                    save(folder/'verification.json', dict(approval_committed_after_service_exit=True, venue_posts=0))
                    return
            await until(lambda:sum('post' in r for r in witness())==i+1,'post '+alias,6)
            if rolling:
                assert sum(r['type']=='ORDER_INSTALLED' for r in events()) == i + 1
            if crash and i==1:
                await until(lambda:sum(r['type']=='ORDER_INSTALLED' for r in events())==2,'durable second order',4)
                before=events()
                assert sum(r['type']=='FILL_APPLIED' for r in before)==1
                assert sum(r['type']=='ORDER_ACKNOWLEDGED' for r in before)==1
                save(folder/'before-crash.json',before)
                for role in ('worker','service'):
                    proc=children.procs[role]
                    assert proc.poll() is None
                    proc.kill()
                    proc.wait(timeout=5)
                (folder/'first-service-exited').touch()
                (folder/'service-ready.json').unlink()
                (folder/'service.log').rename(folder/'service-first.log')
                start('service','trading-service')
                await children.ready('service')
                assert sum(r['type']=='FILL_APPLIED' for r in events())==1
                (folder/'allow-finality').touch()
                await until(lambda:sum(r['type']=='ORDER_TERMINAL' for r in events())==2,'recovered terminal',12)
                break
            await until(lambda:sum(r['type']=='ORDER_ACKNOWLEDGED' for r in events())==i+1,'ack '+alias,4)
            assert sum(r['type']=='FILL_APPLIED' for r in events())==i
            (folder/'allow-finality').touch()
            await until(lambda:sum(r['type']=='ORDER_TERMINAL' for r in events())==i+1,'final '+alias,4)
            (folder/'allow-finality').unlink()
            if rolling and i==0:
                # The next pair was absent at boot. A wrong oracle must stay ineligible.
                assert not upcoming.exists()
                upcoming.write_text(future.replace('fixture-oracle','unauthorized'))
                await until(lambda:status().get('controlled_discovery_waiting'),'discovery blocked',2)
                await asyncio.sleep(.35)
                assert not any(e['type']=='INTERVAL_PAIR_REGISTERED' for e in events())
                assert 'alternate-1' not in status()['controlled_series_balance']['inventory']
                temp=upcoming.with_suffix('.pending')
                temp.write_text(future)
                # Windows can hold the old file open during discovery. Keep the
                # atomic replacement and retry only that transient sharing error.
                for attempt in range(21):
                    try:
                        temp.replace(upcoming)
                        break
                    except PermissionError:
                        if attempt == 20:
                            raise
                        await asyncio.sleep(.025)
                await until(lambda:'alternate-1' in status()['controlled_series_balance']['inventory'],'registered',3)
                # The expired opening market is no longer discoverable at restart.
                (discovery/f'{begin}.json').rename(discovery/'closed')
            if resume and i==0:
                await until(lambda:b'INTERVAL_SETTLED' in (folder/'worker.log').read_bytes(),'first settlement')
                if auto:
                    # Journal registration precedes the asynchronous WS handshake.
                    # Observe this epoch on the wire before injecting the crash.
                    await until(lambda:('512','513') in books.connections,'pre-crash subscription',4)
                    before_restart=len(books.connections)
                    retries=list((folder/'service-status.readers').glob('1-*/retry.json'))
                    if not worker_only:
                        assert retries and any(load(p)['generation']>=3 for p in retries)
                    save(folder/'subscriptions-before.json',books.connections)
                if supervised:
                    old_pids={role:component(role)['pid'] for role in ('service','worker')}
                    assert children.procs['supervisor'].poll() is None
                    assert old_pids['service']==load(folder/'service-ready.json')['pid']
                    # Kill exactly the selected child of this disposable Supervisor.
                    import signal
                    if worker_only:
                        assert old_pids['worker']==load(folder/'worker-ready.json')['pid']
                        duplicate=call('concurrent',worker,'--interval-paper')
                        assert duplicate.returncode and b'INTERVAL_INSTALL_DENIED' in duplicate.stderr
                        os.kill(old_pids['worker'],signal.SIGTERM)
                    else:
                        os.kill(old_pids['service'],signal.SIGTERM)
                else:
                    for role in ('worker','service'):
                        proc=children.procs[role]
                        assert proc.poll() is None
                        proc.kill()
                        proc.wait(timeout=5)
                        (folder/(role+'.log')).rename(folder/(role+'-first.log'))
                    (folder/'service-ready.json').unlink()
                if worker_only:
                    await until(lambda:component('worker').get('restart_state')=='PROCESS_READY'
                        and component('worker').get('pid')!=old_pids['worker'],'Worker rejoin',7)
                    assert component('worker')['restart_attempts']==1
                    assert component('service')['pid']==old_pids['service']
                    assert load(folder/'service-ready.json')['pid']==old_pids['service']
                    assert not (folder/'peer-account.json').exists()
                    assert not (folder/'peer-tape').exists()
                    assert len([r for r in witness() if 'post' in r])==1
                    assert b'SERIES_WORKER_REATTACHED' in (folder/'service-status.management.log').read_bytes()
                    save(folder/'restarted.json',load(report))
                else:
                    # Evidence from the independent venue, never reconstructed from Core.
                    observed,=[r['post'] for r in witness() if 'post' in r]
                    cutoff=time.time_ns()
                    assert observed['shares']==20 and observed['principal']==5000000 and observed['fee']==200000
                    trade=dict(venue_order_id=observed['id'],client_order_id=cfg['client_namespace']+'-1',
                        native_trade_id='137:'+observed['tx']+':5',instrument=inst,side='BUY',
                        qty='20',gross_quote='5',price='0.25',fee='0.2',fee_asset='pUSD',at_ns=cutoff)
                    record=dict(sequence=1,prev='0'*64,payload=trade)
                    record['digest']=hashlib.sha256(json.dumps(record,separators=(',',':'),sort_keys=True).encode()).hexdigest()
                    (folder/'peer-tape').write_text(json.dumps(record)+'\n')
                    balances=[dict(asset=z['instrument'],free='20' if z==claims[0] else '0',locked='0')
                              for pair in all_claims for z in pair['outcomes']]
                    balances.append(dict(asset='pUSD',free='5.5',locked='0'))
                    save(folder/'peer-account.json',dict(schema='myrmeon-account-witness/1',
                        risk_domain=cfg['domain']['risk_domain'],venue='polymarket',account=cfg['domain']['account'],
                        product='PREDICTION_CLAIM',cutoff_ns=cutoff,coverage=dict(from_ns=0,through_ns=cutoff,complete=True),
                        balances=balances,positions=[],settlements=[]))
                    if supervised:
                        await until(lambda:all(component(k).get('restart_state')=='PROCESS_READY'
                            and component(k).get('pid')!=old for k,old in old_pids.items()),'supervisor restart',7)
                        assert all(component(k)['restart_attempts']==1 for k in old_pids)
                        save(folder/'restarted.json',load(report))
                    else:
                        start('service','trading-service')
                        await children.ready('service')
                    await until(lambda:load(folder/'service-status.recovery.json')['status']=='RESTORED','verified recovery',5)
                    if not supervised:
                        children.start('worker',[account.worker,'--interval-paper',folder/'worker.json'])
                    if not auto:
                        await until(lambda:status()['send_control']=='SCOPED_RESTART_AUTHORIZED','automatic release',4)
                    else:
                        await until(lambda:('512','513') in books.connections[before_restart:],'post-restart subscription',4)
                        save(folder/'subscriptions-after.json',books.connections[before_restart:])
                        assert status()['send_control']=='AWAITING_SEND_GRANT'
                # Give the new generation time to obtain its own account match.
                # A decision arriving before that match must remain restricted.
                await asyncio.sleep(max(0,(begin-time.time_ns())/1e9+period-max(1.5,lead)))
                publish(folder,'x',inst)
                f=load(folder/'x.json')
                f.update(ready_file=str(folder/'x2-ready.json'),raw_dir=str(folder/'x2-raw'))
                save(folder/'x2.json',f)
                start('x2','reader')
        if supervised:
            await until(lambda:component('worker').get('exit_code')==0,'worker finished',period+4)
        else:
            await until(lambda:children.procs["worker"].poll() is not None,'worker finished')
            assert (children.procs['worker'].returncode==0)==(not crash)
        retry=call('retry',dict(worker,attempt_file=str(folder/'new-attempt.json')),'--interval-paper')
        assert retry.returncode and b'INTERVAL_INSTALL_DENIED' in retry.stderr,retry.stderr
        if crash:
            state=status()
            assert state['gateway_stopped'] and state['send_control'] in ('PARENT_STOP','AWAITING_SEND_GRANT','UNKNOWN_CONTROL')
        rows=events()
        save(folder/'events.json',rows)
        lines=[json.loads(line) for line in (folder/'worker.log').read_text().splitlines()
               if not supervised or line.startswith('{')]
        if resume and not supervised:
            lines=list(map(json.loads,(folder/'worker-first.log').read_text().splitlines()))+lines
        if paired:
            rejected={r['slot_id'] for r in lines if r.get('actions') and r['actions'][0]['reason']=='FALSE'
                      and r['actions'][0]['ask']=='0.51'}
            assert rejected=={'alternate-0','period-1'},rejected
        submits=[r for r in lines if r.get('type')=='CONTROLLED_SUBMITTED']
        ends=[r for r in lines if r.get('type')=='INTERVAL_SETTLED']
        expected_slots=['period-0','alternate-1' if paired else 'period-1'] if derive else ['A','B']
        assert [r['slot_id'] for r in submits]==expected_slots
        assert [r['slot_id'] for r in ends]==expected_slots[:1 if crash else 2]
        assert ends[0]['confirmed_at_ns']<submits[1]['t']
        assert all(Decimal(s['cost'])==Decimal('5.2') and s['state']=='FILLED' for s in ends)
        assert [r['received_tif'] for r in witness() if 'received_tif' in r]==tifs
        posts=[r for r in witness() if 'post' in r]
        assert [r['wire']['tokenId'] for r in posts]==expected_assets
        assert len(set(r['wire']['maker'] for r in posts))==1
        def select(k):return [r for r in rows if r['type']==k]
        orders,fills,term=map(select,['ORDER_INSTALLED','FILL_APPLIED','ORDER_TERMINAL'])
        assert len(orders)==len(fills)==len(term)==2
        if paired:
            registration,=select('INTERVAL_PAIR_REGISTERED')
            assert rows.index(registration)<rows.index(orders[1])
            assert registration['payload']['condition']==markets[1]['conditionId']
            assert [x['asset_id'] for x in registration['payload']['claims']]==['512','513']
            assert registration['stream_epoch']==1
            if rolling:
                assert registration['payload']['market_proof']==future
        if resume or crash:
            assert [r['stream_epoch'] for r in fills]==([1,1] if worker_only else [1,2])
        assert rows.index(term[0])<rows.index(orders[1])
        money=Decimal(cash)
        for i in range(2):
            o=orders[i]['payload']
            tr=fills[i]['payload']
            end=term[i]['payload']
            assert o['strategy']==strategy and o['instrument']==names[i] and o['native_order']['order_type']==tifs[i]
            assert o['decision_key']==submits[i]['decision_key']
            assert o['order_id']==posts[i]['post']['metadata'][2:]==fills[i]['order_ref']
            assert tr['native_trade_id']=='137:'+posts[i]['post']['tx']+':5'
            assert Decimal(tr['qty'])==20 and Decimal(tr['report']['gross_quote'])==5 and Decimal(tr['fee'])==Decimal('.2')
            assert end['state']=='FILLED' and Decimal(end['released'])==Decimal('.3')
            assert money>=Decimal(o['reserved_cash'])==Decimal('5.5')
            money+=Decimal(end['released'])-Decimal(o['reserved_cash'])
        assert money==Decimal('.3')
        result=dict(malformed=malformed,mode=MODE,order_types=tifs,assets=expected_assets,opening=cash,remaining_computed=str(money),fills=2,duplicate_slot=dup.stderr.decode(),mismatch=foreign.stderr.decode(),retry=retry.stderr.decode(),wrong_tif=wrong.stderr.decode(),settled=ends)
        if paired:
            def balanced():
                snapshot=status()
                b=snapshot.get('controlled_series_balance')
                if b and Decimal(b['free'])==money and Decimal(b['reserved'])==Decimal(b['settlement_due'])==0:
                    return b
            actual=await until(balanced,'authoritative closing balance',6)
            assert {k:Decimal(v) for k,v in actual['inventory'].items()}=={
                'period-0':20,'alternate-0':0,'period-1':0,'alternate-1':20}
            result['ledger']=actual
            if rolling: result.update(rolling=True,late_discovery=True,wrong_oracle_blocked=True)
        if resume:
            assert [r['stream_epoch'] for r in orders]==([1,1] if worker_only else [1,2])
            result.update(recovered_epoch=1 if worker_only else 2,worker_only=worker_only,second_order_after_resume=True)
        if crash:
            result.update(recovered_epoch=2,send_control=state['send_control'],gateway_stopped=state['gateway_stopped'])
        if auto:
            assert books.connections.count(("512","513"))>=2 and books.connections[:before_restart].count(("256","257"))>=(1 if worker_only else 4),books.connections
            watches=[r["watch_assets"] for r in witness() if 'watch_assets' in r]
            assert 0 in watches and 1 in watches
            result.update(managed_subscriptions=books.connections,watch_observations=watches)
        if worker_only:
            assert ('512','513') in books.connections[before_restart:]
            assert len(list(folder.glob('attempt.json.epoch-1.session-*')))==1
            assert (folder/'attempt.json').exists()
            assert not any(b'SERIES_NEXT_WINDOW_AUTHORIZED' in line
                           for line in (folder/'service-status.management.log').read_bytes().splitlines())
        if supervised: result.update(supervised_restart=True)
        save(folder/'verification.json',result)
        print(result)
    finally:
        if auto: server.close()
        if supervised and (sup_proc:=children.procs.get('supervisor')) and sup_proc.poll() is None:
            subprocess.run(['taskkill','/PID',str(sup_proc.pid),'/T','/F'],capture_output=True,timeout=10,check=True)
        children.close()
if __name__=='__main__':
    if sys.argv[4:] not in ([], ['--paired','--rolling','--resume','--auto','--supervised','--worker-only'], ['--paired','--rolling','--resume','--auto','--supervised'], ['--paired','--rolling','--resume','--auto'], ['--paired','--reader-eof'], ['--derive'], ['--paired'], ['--paired','--crash'], ['--paired','--resume'], ['--paired','--rolling'], ['--paired','--rolling','--resume'], ['--paired','--rolling','--crash'], ['--paired','--rolling','--before-commit']):
        raise SystemExit(__doc__)
    root=Path(sys.argv[3]).resolve()
    root.mkdir()
    doc,_=account.setup(root)
    with database(root,Path(sys.argv[2]).resolve()) as db:
        asyncio.run(test(root,db,doc))
