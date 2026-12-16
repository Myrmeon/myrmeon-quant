const fs = require("node:fs");
const path = require("node:path");
const assert = require("node:assert/strict");
const root = path.join(__dirname, "..");
const ts = require(path.join(root, "desktop/node_modules/typescript"));
const source = fs.readFileSync(path.join(root, "desktop/src/pages/lane/retirement.ts"), "utf8");
const { outputText } = ts.transpileModule(source, { compilerOptions: {
  module: ts.ModuleKind.CommonJS, target: ts.ScriptTarget.ES2022,
} });
const api = {};
new Function("exports", outputText)(api);
const sample = id => ({
  id, contract: "operator-" + id, account: "fixture", strategy: "synthetic", observed_at_ns: "1778000000123456789",
  retirement_verified: true, account_matched: true, restored: true, stopped: true, stop_durable: true,
  draining: true, reduction_durable: true, journal_blocked: false, economic_sequence: "4", durable_prefix: "4",
  position_count: 0, unknown_count: 0, unsettled: false, orders_state: "CLEAR", economic_state: "CLEAR",
});
async function testGroup() {
  const open = id => ({ ...sample(id), stopped:false, retirement_verified:false, reducing:false,
    venue:"fixture", product:"SPOT", instrument:"X", outcome:"SPOT", expires_at:"fixture",
    draining:false, reduction_durable:false, group_exit_ready:true, handoff_protection:false,
    revision:"1".repeat(64), exit_supported:true, position_count:1, economic_state:"PENDING" });
  const inspect = async (patch={}) => api.inspectRetirements(["a","b"],
    async ({id}) => ({...open(id), ...(id === "b" ? patch : {})}));
  for (const patch of [{id:"a"},{contract:"operator-a"},{account_matched:false},{unknown_count:1},
    {group_exit_ready:false},{group_exit_ready:undefined},{exit_supported:false},{stopped:true},
    {unsettled:true},{journal_blocked:true},{revision:""},{restored:false}]) {
    assert.equal(api.reviewRetirements(await inspect(patch)), undefined);
  }
  const execute = async (fault, initial={}) => {
    const states={a:open("a"),b:{...open("b"),...initial}};
    const run = api.reviewRetirements(await inspect(initial));
    const writes=[];
    const controller=new AbortController();
    let reads=0;
    const call = async req => {
      const r=states[req.id];
      if(req.operation==="STATUS"){
        reads++;
        if(reads===2 && fault==="stale") return {...r,revision:"a".repeat(64)};
        if(reads===2 && fault==="handoff") return {...r,handoff_protection:true};
        if(reads===3 && fault==="restart") return {...r,revision:"f".repeat(64)};
        if(reads===3 && fault==="pending") return {...r,reduction_durable:false};
        return {...r};
      }
      assert.equal(req.revision,r.revision);
      writes.push(req.id+":"+req.operation);
      if (req.operation==="REDUCE_ONLY") {
        assert.equal(r.reducing,false);
        r.revision="2".repeat(64);
        r.reducing=true;
        r.reduction_durable=true;
        if (fault==="abort") controller.abort();
        if (fault==="lost") throw new Error("ambiguous");
      } else {
        assert.equal(req.operation,"CLOSE_AND_STOP");
        assert.ok(states.a.reduction_durable && states.b.reduction_durable);
        assert.equal(req.group_guard,"durable_reduction");
        assert.equal(r.draining,false);
        r.draining=true;
        if(fault==="late") throw new Error("lost close reply");
      }
      return {...r};
    };
    const result=await run(call,()=>{},controller.signal);
    const count=writes.length;
    assert.ok((await run(call,()=>{},controller.signal)).failed);
    assert.equal(writes.length,count);
    return {writes,result,reads};
  };
  const freeze=["a:REDUCE_ONLY","b:REDUCE_ONLY"];
  const close=["a:CLOSE_AND_STOP","b:CLOSE_AND_STOP"];
  const ok=await execute("pending");
  assert.deepEqual(ok.writes,[...freeze,...close]);
  assert.equal(ok.reads,5);
  assert.deepEqual(ok.result,{requested:["a","b"]});
  for(const fault of ["stale","handoff","restart","abort","lost","late"]){
    const test=await execute(fault);
    assert.ok(test.result.failed);
    assert.deepEqual(test.writes,({stale:[],handoff:[],restart:freeze,abort:freeze.slice(0,1),
      lost:freeze.slice(0,1),late:[...freeze,close[0]]})[fault]);
  }
  const restricted={reducing:true,reduction_durable:true};
  assert.deepEqual((await execute("",restricted)).writes,[freeze[0],...close]);
  assert.deepEqual((await execute("",{...restricted,draining:true})).writes,[freeze[0],close[0]]);
  assert.deepEqual((await execute("",{...restricted,...sample("b")})).writes,[freeze[0],close[0]]);
  console.log("Group review, failure boundaries, durable barrier, interruption and resume passed.");
}
(async () => {
  if (process.argv.includes("--fixture")) {
    // The temporary two-service fixture owns all native processes and maps
    // a/b to its own loopback endpoints. No credentials or endpoint arguments.
    const input = require("node:readline").createInterface({ input: process.stdin });
    const stream = input[Symbol.asyncIterator]();
    const call = async request => {
      console.log(JSON.stringify(request));
      const {value, done} = await stream.next();
      assert.equal(done, false);
      return JSON.parse(value);
    };
    const rows = await api.inspectRetirements(["a", "b"], call);
    const review = api.reviewRetirements(rows);
    assert.ok(review, JSON.stringify(rows.map(r => r.row && [
      r.row.product, r.row.group_exit_ready, r.row.account_matched, r.row.unknown_count, r.row.unsettled
    ])));
    const result = await review(call, () => {}, new AbortController().signal);
    assert.deepEqual(result, { requested:["a","b"] });
    console.log(JSON.stringify({done:true}));
    input.close();
    return;
  }
  await testGroup();
  const received = [];
  const inspect = async (change = {}, ids = ["a","b"]) => {
    received.length = 0;
    const rows = await api.inspectRetirements(ids, async request => {
      received.push(request);
      if (request.id === "b" && change === null) throw new Error("offline");
      return { ...sample(request.id), ...request.id === "b" ? change : {} };
    });
    if (received.length) assert.deepEqual(received, ids.map(id => ({ id, operation: "STATUS" })));
    return rows.map(r => r.verified);
  };
  assert.deepEqual(await inspect(), [true,true]);
  for (const change of [null, {id:"x"}, {position_count:1}, {economic_state:"PENDING"},
      {account_matched:false}, {retirement_verified:undefined}, {reduction_durable:false}, {stop_durable:false},
      {unsettled:true}, {unknown_count:1}, {orders_state:"PENDING"}, {economic_sequence:"5"},
      {journal_blocked:true}, {observed_at_ns:"invalid"}, {restored:false}, {stopped:false}]) {
    assert.deepEqual(await inspect(change), [true,false]);
  }
  assert.deepEqual(await inspect(null, ["a","b","c"]), [true,false,true]);
  assert.deepEqual(await inspect({contract:"operator-a"}), [false,false]);
  assert.deepEqual(await inspect({}, ["a","a"]), [false,false]);
  assert.equal(received.length, 0);
  assert.deepEqual(await inspect(), [true,true]);
  if (process.argv.includes("--snapshots")) {
    const snapshots = JSON.parse(fs.readFileSync(0, "utf8"));
    assert.equal(snapshots.length, 2);
    for (const [index, frame] of snapshots.entries()) {
      const rows = await api.inspectRetirements(["a","b"], async ({id, operation}) => {
        assert.equal(operation, "STATUS");
        return { ...frame[id === "a" ? 0 : 1], id, account: "test-" + id };
      });
      assert.deepEqual(rows.map(r => r.verified), [true, index === 1]);
    }
    console.log("Native snapshots verified through workbench projection, 1/2 then 2/2.");
  }
  console.log("Read-only contract checks passed including missing evidence, duplicate bindings and recovery.");
})().catch(e => { console.error(e); process.exitCode=1; });
