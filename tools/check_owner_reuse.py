"""Run only against the controlled Binance TLS peer and a disposable PostgreSQL."""
from check_supervised_retirement import Retirement, ObservedPeer, wait_for
import json, os, sys, time, tempfile, secrets, subprocess
from pathlib import Path
from decimal import Decimal
from hashlib import sha256
from check_supervised_execution import EXE, cli, database, demo, read, save, supervised, stop_test_supervisor
from unittest.mock import patch
from types import SimpleNamespace
from datetime import datetime, timezone, timedelta

class Peer(ObservedPeer):
    def balances(self):
        size=Decimal(0)
        cash=Decimal(10000)
        for order,fills in self.orders.values():
            for f in fills:
                q=Decimal(f['qty'])*(1 if order['side']=='BUY' else -1)
                size+=q
                cash-=q*Decimal(f['price'])+Decimal(f['commission'])
        return size,cash,Decimal(0)
    def holdings(self):
        _,cash,_=self.balances()
        rows=[dict(asset="USDT",free=format(cash,'f'),locked="0")]
        for symbol in getattr(self,'symbols',('BTCUSDT',)):
            qty=sum((Decimal(f['qty'])*(1 if r['side']=='BUY' else -1)
                     for r,fs in self.orders.values() if r['symbol']==symbol for f in fs),Decimal(0))
            rows.append(dict(asset=symbol[:-4],free=format(qty,'f'),locked="0"))
        return rows
    def route(self,method,path,params):
        if method=='GET' and path=='/api/v3/openOrders':
            return 200,[dict(row) for row,_ in list(self.orders.values()) if row['status']=='NEW' and params.get('symbol',row['symbol'])==row['symbol']]
        if method=='GET' and path=='/api/v3/account':
            return 200,dict(uid=7819,accountType='SPOT',canTrade=True,balances=self.holdings())
        if path=='/api/v3/order' and method=='POST' and params['timeInForce']=='GTC':
            client=params['newClientOrderId']
            assert client not in self.submitted
            self.submitted.add(client)
            row=dict(symbol=params["symbol"],clientOrderId=client,orderId=9000+len(self.submitted),
                origQty=params['quantity'],executedQty='0',price=params['price'],side=params['side'],type='LIMIT',
                timeInForce='GTC',status='NEW',transactTime=int(time.time()*1000))
            self.orders[client]=(row,[])
            return 200,dict(row,fills=[])
        if path=='/api/v3/order' and method=='DELETE':
            key=params['origClientOrderId']
            row,_=self.orders[key]
            assert row['status']=='NEW' and not self.cancelled.is_set()
            row.update(status='CANCELED')
            self.cancelled.set()
            return 200,dict(row,origClientOrderId=key,clientOrderId=params['newClientOrderId'])
        if path=='/api/v3/account/commission':
            return 200,dict(symbol=params["symbol"],discount=dict(enabledForAccount=False,enabledForSymbol=False))
        return super().route(method,path,params)

def witness(out,svc,peer):
    # Derive the complete test evidence only from the isolated exchange.
    domain=svc['domain']
    with peer.lock:
        qty,wallet,_=peer.balances() if domain['product']=='SPOT' else (None,peer.snapshot()[0],None)
        cutoff=time.time_ns()
        statement=dict(schema='myrmeon-account-witness/1',account=domain['account'],risk_domain=domain['risk_domain'],
            venue=domain['venue'],product='SPOT',cutoff_ns=cutoff,coverage=dict(from_ns=0,through_ns=cutoff,complete=True),
            balances=peer.holdings(),
            positions=[],settlements=[])
        if domain['product']=='PERP':
            statement.update(product='PERP',positions=peer.axes())
        save(out/'peer-account.json',statement)
        prev='0'*64
        with (out/'peer-trades.jsonl').open('x') as tape:
            for n,(row,(trade,)) in enumerate(peer.orders.values(),1):
                payload=dict(client_order_id=row['clientOrderId'],venue_order_id=str(row['orderId']),
                    native_trade_id=str(trade['id']),at_ns=trade['time']*1000000,side=row['side'],qty=trade['qty'],
                    price=trade['price'],fee=trade['commission'],fee_asset=trade['commissionAsset'],instrument=row['symbol'])
                obj=dict(prev=prev,sequence=n,payload=payload)
                prev=sha256(json.dumps(obj,sort_keys=True,separators=(',',':')).encode()).hexdigest()
                print(json.dumps(dict(obj,digest=prev)),file=tape)

def check(args,root):
    retire=Retirement('full')
    retire.peer=Peer
    with supervised(args,root,'SPOT','graph',retirement=retire) as (out,peer,p,result,count,control,env):
        print(result['status'],flush=True)
        assert p.poll() is None and result['status'] in ('ARMED','SERVICE_AUTHORIZED')
        svc=read(out/'service.json')
        assert svc['mode']=='LIVE_CONTROLLED' and peer.address.startswith('127.0.0.1:')
        with patch.dict(os.environ,env),patch.dict(cli['native'].__globals__,binary=lambda n:args.bin_dir/(n+EXE)):
            cfg = str(out/'control.json')
            def call(action, payload):
                save(out/'probe.json',payload)
                return control('--config',cfg,'--action',action,*(['--principal','private-operator'] if action=='capital' else []),'--request',str(out/'probe.json'),'--command-id',secrets.token_hex(16))
            def state():
                return call('capital',dict(action='STATUS'))['capital']
            def view(contract):
                return call('operator-contract',dict(operation='STATUS',contract=contract))
            def history(contract=None):
                return control('history-live',str(out),'orders','0','25',*([contract] if contract else []))['data']
            refs = {}
            expiry=(datetime.now(timezone.utc)+timedelta(minutes=10)).isoformat(timespec='seconds')
            w=read(out/'worker.json')
            scope={k:w[k] for k in ('instrument','venue','product')}
            def send(i, tif='IOC'):
                if not i:
                    rules=retire.rules("SPOT")[:1]
                    rules[0]['when']['items'][0]['right']=demo.constant(110)
                    rules[0]['when']['items'].append(cli['compare'](dict(kind='CASH_FREE'),'GT','1950'))
                    intent=dict(kind='CONTINUOUS',capital='2000',expires_at=expiry)
                else:
                    action=dict(kind="PLACE_NATIVE",side='BUY',native_order=dict(order_type='LIMIT',time_in_force=tif),
                                price=demo.constant(105),quantity=dict(kind='CONST',value='0.01'))
                    rules=[dict(id='submit',when=dict(kind='ALWAYS'),action=action)]
                    intent=dict(kind='SINGLE_EXECUTION',capital='1000',expires_at=expiry,execution_id='exec-'+str(i))
                target='ETHUSDT' if not i and args.second_spot else scope['instrument']
                plan=cli['compose']('tickets' if i else 'extra',dict(scope,instrument=target),dict(w['source_bindings'][0],instrument=target),rules)
                plan['strategy_version']='v'+str(i+1)
                req=cli['native']("myrmeon-replay","--research",request=dict(plan,action="compose"))['request']
                values=out,svc,intent,req,cli['authorization_expiry_ns'](expiry),sha256(str(i).encode()).hexdigest()
                if i==1 and i not in refs:
                    try:
                        cli['personal_book'](out,svc,dict(intent,capital='7000'),*values[3:])
                    except ValueError as error:
                        assert 'Insufficient unallocated' in str(error),error
                    else:
                        raise AssertionError("additional order exceeds remaining pool")
                    assert len(peer.submitted)==2,len(peer.submitted)
                preview=cli['personal_book'](*values)
                refs[i]=preview['contract']
                result=cli['personal_book'](*values,submit=preview)
                print('committed',i,result['status'],flush=True)
            send(0)
            try:
                wait_for(lambda:len(peer.orders),lambda x:x>=2,seconds=10)
            except AssertionError:
                for f in [*out.rglob('worker.log'), *out.rglob('process.log')]:
                    print(f.read_text()[-600:])
                raise
            time.sleep(1.5)
            if '--cancel' in sys.argv:
                send(1,'GTC')
                current=wait_for(lambda:view(refs[1]),lambda v:v['orders'] and v['orders'][0]['cancelable'],seconds=7)
                order=current['orders'][0]
                request=dict(operation='CANCEL',contract=refs[1],revision=current['revision'],order=order['id'],order_revision=order['revision'])
                ack=call('operator-contract',request)
                assert ack['status']=='OK' and peer.cancelled.wait(5),ack
                done=wait_for(lambda:view(refs[1]),lambda v:v['orders'][0]['state'] in ('CANCELED','CANCELLED'))
                assert not done['orders'][0]['cancelable']
                print('PASS cancel',done['orders'][0]['state'],flush=True)
                return
            samples=[]
            matches={}
            for i in range(1,int(sys.argv[3])+1):
                risk=read(out/'service-status.json')['responsibilities']['risk']['account_watch']
                print('watch',i,risk['state'],round(risk['remaining_ns']/1e9,2),flush=True)
                if risk.get("last_match_ns") is not None:
                    matches[risk["last_match_ns"]]=risk["cut"]
                start=time.perf_counter()
                send(i)
                try:
                    wait_for(lambda:len(peer.submitted),lambda x:x==i+2,seconds=9)
                except AssertionError:
                    print('failure',read(out/'service-status.json').get('capital_workers'))
                    for f in sorted(out.rglob('worker.log'),key=lambda x:x.stat().st_mtime)[-3:]:
                        print(f.read_text()[-600:])
                    cap=cli['capital_command'](SimpleNamespace(input=None,capital_action='status',lane=out,
                        principal='private-operator',capability=None,execution_id='exec-'+str(i),grant_id='desk-'+sha256(svc['timeline'].encode()).hexdigest()[:24],grant_generation=1))
                    print('failed attempt',cap)
                    raise
                samples.append(round(1000*(time.perf_counter()-start),2))
                time.sleep(.4)
            print("preview_to_peer_observed_ms",samples,"watch_cuts",list(matches.values()),flush=True)
            if "--watch-benchmark" in sys.argv:
                assert len(set(matches.values()))>=3 and min(matches.values())<max(matches.values()),matches
            time.sleep(1)
            count=int(sys.argv[3])
            assert len(peer.submitted)==count+2 and len(peer.orders)==count
            assert len(history())==1 and len(history(refs[0]))==1
            for ix in {1,2,3,count}:
                rows=history(refs[ix])
                assert len(rows)==1,rows
                print('receipt',ix,str(rows[0])[:200],flush=True)
            assert len(view(refs[count])['orders'])==1
            for i in (1,count):
                try:
                    send(i)
                except ValueError as exc:
                    assert 'Execution ID' in str(exc),exc
                else:
                    raise AssertionError('repeated execution ID')
            snapshot=state()
            assert len(snapshot['allocations'])==2
            books={row['strategy_id']:row for row in snapshot['allocations']}
            primary=history()[0]['client_order_id']
            extra=history(refs[0])[0]['client_order_id']
            assert primary != extra and primary in peer.orders and extra in peer.orders
            if args.second_spot:
                assert view(refs[0])['instrument']==peer.orders[extra][0]['symbol']=='ETHUSDT'
                assert all(row['symbol']=='BTCUSDT' for k,(row,_) in peer.orders.items() if k!=extra)
                print('verified independent BTC and ETH routes',peer.holdings(),flush=True)
            for strategy,items in [('extra',[peer.orders[extra]]),('tickets',[v for k,v in peer.orders.items() if k not in (primary,extra)])]:
                book=books[strategy]
                spent=sum(Decimal(f['price'])*Decimal(f['qty']) for r,fs in items for f in fs)
                fees=sum(Decimal(f['commission']) for r,fs in items for f in fs)
                assert Decimal(book['deployed_capital'])==spent,(strategy,book,spent,fees,peer.orders.get(extra))
                assert Decimal(book['free_cash'])+spent+fees==Decimal(book['principal'])
            print('verified principal, cash, fills and fees',flush=True)
            print('balances',peer.balances(),flush=True)
            if args.shared_exit:
                original=svc['execution_risk']['manual_operator']
                before_exit=view(original)
                assert before_exit['exit_supported'] and not view(refs[0])['exit_supported']
                call('operator-contract',dict(operation='CLOSE_AND_STOP',contract=original,revision=before_exit['revision']))
                closed=wait_for(lambda:view(original),lambda v:v['stopped'] and v['retirement_verified'],seconds=32)
                assert closed['position_count']==0 and not view(refs[0])['stopped'] and not view(refs[count])['stopped']
                assert len(peer.submitted)==count+3
                actual={row['asset']:Decimal(row['free']) for row in peer.holdings() if row['asset']!='USDT'}
                assert actual==({'BTC':Decimal('0.015'),'ETH':Decimal('1')} if args.second_spot else {'BTC':Decimal('1.015')}),actual
                print('verified scoped wind-down, other holdings unchanged',flush=True)
            stop=control('--config',cfg,'--action','stop','--strategy','extra','--command-id',secrets.token_hex(16),'--reason','manual strategy stop')
            assert stop['status']=='STOPPED' and stop['strategy_stopped'] and not stop['gateway_stopped'],stop
            assert view(refs[0])['stopped'] and not view(refs[count])['stopped']
            send(count+1)
            expected=count+3+int(args.shared_exit)
            wait_for(lambda:len(peer.submitted),lambda n:n==expected)
            time.sleep(.7)
            final=state()
            before=len(peer.submitted)
            assert before==expected
            assert len(state()['allocations'])==2
            stop_test_supervisor(p)
            witness(out,svc,peer)
            restarted=[]
            orig=subprocess.Popen
            def spawn(cmd,*a,**kw):
                child=orig(cmd,*a,**kw)
                if Path(cmd[0]).stem=='myrmeon-supervisor':
                    restarted.append(child)
                return child
            try:
                with patch.object(subprocess,'Popen',spawn):
                    try:
                        cli['resume_owner'](out)
                    except ValueError:
                        report=read(out/'supervisor-report.json')
                        print('recovery',report['state'],{k:(v.get('status'),v.get('detail'),v.get('restore_reason')) for k,v in report['components'].items()},flush=True)
                        raise
                assert len(restarted)==1
                ready=read(out/'service-ready.json')
                print('restart',ready['restore_epoch'],ready['reconciled_in_memory'],flush=True)
                if not ready['reconciled_in_memory']:
                    print('restore error',str(read(out/'service-status.recovery.json'))[:1300],flush=True)
                assert ready['restore_epoch']==2 and ready['reconciled_in_memory'] and ready['stopped']
                recovered=wait_for(lambda:view(refs[count+1]),lambda v:v['restored'])
                assert recovered['stopped'] and len(recovered['orders'])==1
                for field in ('allocations','contracts'):
                    def projection(rows):
                        return sorted([(r['strategy_id'],r.get('contract_id'),r.get('free_cash'),r.get('deployed_capital')) for r in rows])
                    assert projection(state()[field])==projection(final[field])
                assert len(peer.submitted)==before and len(history(refs[1]))==1
                print('PASS',len(peer.submitted),len(peer.orders),peer.balances(),flush=True)
            finally:
                for child in restarted:
                    stop_test_supervisor(child)

if __name__=='__main__':
    args=SimpleNamespace(bin_dir=Path(sys.argv[1]).resolve(),pg_bin=Path(sys.argv[2]),pool_fixture=True,shared_exit='--exit' in sys.argv,second_spot='--second' in sys.argv,single_first='--single' in sys.argv)
    with tempfile.TemporaryDirectory() as folder:
        with database(Path(folder),args.pg_bin):
            check(args,Path(folder))
