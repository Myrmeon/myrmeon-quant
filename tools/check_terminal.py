"""Personal tickets via the real capital Worker, Gateway and isolated TLS peer."""
from check_owner_reuse import *
from check_owner_perp import Wallet

class TerminalPeer(Peer):
    def executed_quantity(self,ordinal,qty):
        return qty

    def route(self,method,path,params):
        if method=="POST" and path in ("/api/v3/order","/fapi/v1/order") and params["type"]=="MARKET":
            assert "price" not in params and "timeInForce" not in params
            if self.product=="SPOT" and params["side"]=="BUY":
                assert Decimal(params["quoteNotionalLimit"])==(11 if "--ticket-cap" in sys.argv else 100)
            code, reply=super().route(method,path,dict(params,type="LIMIT",price="100",timeInForce="IOC"))
            row,_=self.orders[params["newClientOrderId"]]
            row.update(price="0",type="MARKET",timeInForce="GTC")
            if "quoteNotionalLimit" in params:
                row["quoteNotionalLimit"]=params["quoteNotionalLimit"]
            if code==200:
                reply.update(row)
            return code,reply
        return super().route(method,path,params)

class PerpPeer(TerminalPeer,Wallet):
    def inventory(self):
        if '--short' not in sys.argv:
            return super().inventory()
        cash=Decimal(10000)
        axes={s:[Decimal(0),Decimal(100)] for s in self.symbols}
        for row, fills in self.orders.values():
            qty=axes[row["symbol"]][0]
            for fill in fills:
                size=Decimal(fill["qty"])
                if row["side"]=="SELL":
                    assert not row["reduceOnly"] and qty==0
                    qty-=size
                else:
                    assert row["reduceOnly"] and size<=-qty
                    qty+=size
                cash-=Decimal(fill["commission"])
            axes[row["symbol"]][0]=qty
        return cash,axes

    def snapshot(self):
        cash,margin,positions=super().snapshot()
        return cash,abs(margin),positions

    symbols=("BTCUSDT",)
    def route(self,method,path,params):
        if method=="GET":
            return Wallet.route(self,method,path,params)
        return super().route(method,path,params)

def verify(args,root):
    args.personal="--personal" in sys.argv
    retire=Retirement("full")
    perp="--perp" in sys.argv
    product="PERP" if perp else "SPOT"
    retire.peer=PerpPeer if perp else TerminalPeer
    with supervised(args,root,product,"graph",retirement=retire) as (out,peer,proc,started,_,control,env):
        assert started["status"]=="SERVICE_AUTHORIZED" and not peer.submitted,started
        svc=read(out/"service.json")
        assert svc["mode"]=="LIVE_CONTROLLED" and peer.address.startswith("127.0.0.1:")
        worker=read(out/"worker.json")
        scope={k:worker[k] for k in ("instrument","venue","product")}
        if "--dynamic" in sys.argv:
            scope["instrument"]="ETHUSDT"
            worker["source_bindings"][0]["instrument"]="ETHUSDT"
        expiry=(datetime.now(timezone.utc)+timedelta(minutes=10)).isoformat(timespec="seconds")
        with patch.dict(os.environ,env),patch.dict(cli["native"].__globals__,binary=lambda n:args.bin_dir/(n+EXE)):
            def operator(**data):
                save(out/"probe.json",data)
                return control("--config",str(out/"control.json"),"--action","operator-contract","--request",str(out/"probe.json"),"--command-id",secrets.token_hex(16))
            sides=("SELL","BUY") if "--short" in sys.argv else ("BUY","SELL")
            for i,side in enumerate(sides if perp else ("BUY","SELL","BUY","BUY")):
                order=dict(side=side,order_type="MARKET",quantity="0.1")
                if i>=2:
                    order.update(order_type="LIMIT",time_in_force="GTC",price="95")
                intent=dict(kind="SINGLE_EXECUTION",order=order,capital="1000",max_order="100",fee_upper_bps=10,
                    max_position_notional="1000",execution=dict(scope,base=scope["instrument"][:-4],quote="USDT"),expires_at=expiry,execution_id="first" if i==0 else "terminal-"+str(i))
                if "--ticket-cap" in sys.argv:
                    intent["max_order"]="11" if not i else "16"
                if "--reject-cap" in sys.argv:
                    intent["max_order"]="1"
                if perp:
                    intent["execution"].update(initial_margin_bps=2000,maintenance_margin_bps=500)
                    if i:order["reduce_only"]=True
                if args.personal:
                    if i>=2:break
                    terms=cli["personal_terms"](intent,svc["domain"],time.time_ns()+20000000000,1)
                    def op(operation,**kw):
                        return cli["personal_control"](out,operation,terms["request_id"],**kw)
                    pin=op("PREVIEW",terms=terms)
                    for _ in range(2):op("SUBMIT",terms=terms,review_sha256=pin["review_sha256"])
                    for _ in range(80):
                        state=op("STATUS")
                        if state["state"] in ("FILLED","REJECTED","PROVEN_NOT_SENT","EXPIRED"):break
                        time.sleep(.1)
                    print("order",state,flush=True)
                    assert state["state"]=="FILLED" and not state["funds_reserved"] and len(peer.orders)==i+1
                    continue
                account=dict(account_id="fixture",revision=1,venue="binance",product=product)
                with patch.dict(cli["native"].__globals__,PROGRAM=Path(__file__).resolve().parents[1]/"release"),patch.dict(cli["native"].__globals__,document=lambda p:read(p.parent.parent/"templates"/p.name) if p.parent.name=="config" else read(p)):
                    _,req=cli["connection_plan"](intent,account,cli["authorization_expiry_ns"](expiry),reuse=scope["instrument"])
                # The controlled peer publishes the synthetic alias registered by its Reader.
                plan=cli["compose"]("desk-tickets",scope,worker["source_bindings"][0],req["program"]["rules"])
                plan["strategy_version"]=req["manifest"]["strategy_version"]
                req=cli["native"]("myrmeon-replay","--research",request=dict(plan,action="compose"))["request"]
                values=out,svc,intent,req,cli["authorization_expiry_ns"](expiry),sha256(str(i).encode()).hexdigest()
                preview=cli["personal_book"](*values)
                assert preview["allocate"]==(i==0)
                receipt=cli["personal_book"](*values,submit=preview)
                assert receipt["status"]=="CONTRACT_COMMITTED"
                if "--reject-cap" in sys.argv:
                    save(out/"status-query.json",dict(action="STATUS",execution_id=intent["execution_id"]))
                    def decision():
                        return control("--config",str(out/"control.json"),"--action","capital","--principal","private-operator","--request",str(out/"status-query.json")).get("receipt")
                    result=wait_for(decision,bool,seconds=12)
                    assert result["disposition"]==dict(disposition="REJECTED",code="RISK_LIMIT") and not peer.submitted,result
                    print("PASS ticket ceiling blocked before venue")
                    return
                status=lambda:operator(operation="STATUS",contract=preview["contract"])
                try:
                    snap=wait_for(status,lambda v:any(o["state"]=="FILLED" if i<2 else o["cancelable"] for o in v["orders"]),seconds=12)
                except Exception:
                    save(out/"status-query.json",dict(action="STATUS",execution_id=intent["execution_id"]))
                    print(control("--config",str(out/"control.json"),"--action","capital","--principal","private-operator","--request",str(out/"status-query.json")).get("receipt"),flush=True)
                    print(control("history-live",str(out),"decisions","0","2",preview["contract"])["data"],flush=True)
                    print(str(read(out/"service-status.json")["responsibilities"]["risk"])[-850:])
                    print(str(read(out/"service-status.json").get("capital_workers"))[-600:])
                    raise
                wait_for(lambda:len(peer.orders),lambda n:n==i+1)
                assert all(row["symbol"]==scope["instrument"] for row,_ in peer.orders.values())
                print("confirmed",i,side,peer.balances(),flush=True)
                if i==2:
                    held=preview["contract"]
                    row=next(o for o in snap["orders"] if o["cancelable"])
                if i==3:
                    assert not peer.cancelled.is_set()
                    # A later ticket cannot cancel an older order under its own ID.
                    try:
                        invalid=operator(operation="CANCEL",contract=preview["contract"],revision=snap["revision"],order=row["id"],order_revision=row["revision"])
                        assert invalid["status"]!="OK"
                    except subprocess.CalledProcessError:
                        pass
                    assert not peer.cancelled.is_set()
                    status=lambda:operator(operation="STATUS",contract=held,order=row["id"])
                    snap=status()
                    assert snap.get("status")=="OK" and [o["id"] for o in snap["orders"]]==[row["id"]],snap
                    operator(operation="CANCEL",contract=held,revision=snap["revision"],order=row["id"],order_revision=row["revision"])
                    assert peer.cancelled.wait(5)
                    other=operator(operation="STATUS",contract=preview["contract"])
                    assert len(other["orders"])==1 and other["orders"][0]["cancelable"],other
                    wait_for(status,lambda v:any(o["state"] in ("CANCELED","CANCELLED") for o in v["orders"]))
            if perp:
                assert peer.snapshot()==(Decimal("9999.99999998"),Decimal(0),[])
                print("PASS USD-M",sides[0],"and reduce-only",sides[1])
                return
            assert peer.balances()[:2]==(Decimal(0),Decimal("9999.99999998"))
            print("PASS Spot buy, sell, cash and inventory" if args.personal else "PASS market buy, market sell after lost response, GTC, cancel, cash and inventory")

if __name__=="__main__":
    args=SimpleNamespace(bin_dir=Path(sys.argv[1]).resolve(),pg_bin=Path(sys.argv[2]),pool_fixture=True,terminal=True,single_first=True,second_spot="--dynamic" in sys.argv)
    with tempfile.TemporaryDirectory() as folder:
        with database(Path(folder),args.pg_bin):
            verify(args,Path(folder))
