"""Isolated MCP dispatch and CLI smoke. Supply the built interval example path."""
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
from unittest.mock import Mock

folder=Path(__file__).resolve().parent
sys.path.insert(0,str(folder.parents[1]/"mcp"))
exe=Path(sys.argv[1]).resolve()
with tempfile.TemporaryDirectory() as tmp:
    root=Path(tmp)
    os.environ.update(MYRMEON_DATA_ROOT=tmp, MYRMEON_MCP_STATE_DIR=str(root/"state"),
        MYRMEON_MCP_AUDIT_LOG=str(root/"audit.jsonl"),
        MYRMEON_MCP_COMPONENTS_BIN=str(exe.with_name("list_components"+exe.suffix)))
    import myrmeon_mcp_server as server
    server.STATE_DIR=root/"state"
    server.LIFECYCLE_STATE_DIR=root/"registry"
    server.AUDIT_LOG=root/"audit"
    instance=server.ManagementFacade(recover_ledger=False)
    # Inspect requested scopes in a test double. No operator grant file needed or changed.
    instance.grants=Mock()
    def call(name,**args):
        server.validate_schema(server.SCHEMAS[name],args)
        instance.grants.reset_mock()
        result=server._dispatch(instance,name,args)
        instance.grants.authorize.assert_called_once_with(tuple(server.TOOL_SCOPES[name]))
        assert not result.is_error,result
        return result.structured_content
    assert call("list_components")["interval"]==call("get_strategy_language")["interval"]
    for name in ("dual",):
        plan=json.loads((folder/(name+".json")).read_text())
        built=call("compose_strategy",interval=plan)
        validated=call("validate_strategy_manifest",request={"interval":plan})
        saved=call("get_component_plan",plan_id=built["plan_id"])
        assert built["plan_id"]==validated["plan_id"]==saved["plan_id"] and saved["interval"]==plan
        print(name,built["plan_id"])
        data=json.dumps(plan)+"\n"
        if name=="dual":
            data+=(folder/"demo.jsonl").read_text()
        def run(mode,data):
            return [json.loads(x) for x in subprocess.check_output([exe,mode],input=data,text=True).splitlines()]
        ticks=run("replay",data)
        assert ticks
        if name=="dual":
            clock=plan["clock"]
            frames=[json.dumps(dict(through_ns=t,now_ns=t)) for t in range(clock["start_ns"],clock["end_ns"],clock["period_ns"])]
            assert ticks==run("shadow",data+"\n".join(frames)+"\n")
            assert ticks[1]["actions"][0]["reason"]=="SHADOW_ONLY"
            assert ticks[3]["outputs"]["y"]=={"error":"STALE"}
            plan["sources"]["x"]["binding"]="another/reference"
            clock["period_ns"]//=2
            other=run("replay",json.dumps(plan)+"\n"+(folder/"alternate.jsonl").read_text())
            assert len(other)==20 and other[1]["t"]==4050000000
            assert other[1]["outputs"]["x"]=="106" and other[1]["actions"][0]["limit"]=="106"
            print("dual",len(ticks),len(other),"ticks, replay and injected shadow identical")

    # Legacy validators never accept an interval document as a deployable manifest.
    legacy=subprocess.run([exe.with_name("validate_strategy_manifest"+exe.suffix)],
        input=json.dumps({"manifest":plan}),text=True,capture_output=True)
    assert legacy.returncode!=0 or not json.loads(legacy.stdout)["ok"]
    print("legacy verifier rejected interval manifest")
