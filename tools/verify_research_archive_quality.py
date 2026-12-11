"""Run actual Rust backtests with a dataset-linked raw archive gap and both policy decisions."""
import argparse
import json
from pathlib import Path
import subprocess
import tempfile


def run(exe, fixture):
    check=json.loads(fixture.read_text(encoding="utf-8-sig"))
    check["runs"]=1
    check["include_semantic_trace"]=False
    archive=dict(integrity="INCOMPLETE",complete=False,unwritten_ranges=[{"first":7,"last":9}])
    check["research_input"]=[dict(dataset_id="checked-history",archive_quality=archive)]
    evidence={}
    with tempfile.TemporaryDirectory() as temp:
        root=Path(temp)
        for name,policy in (("strict",{}),("wrong",{"accept_incomplete":True,"allowed_issues":["OTHER"]}),
                            ("accepted",{"accept_incomplete":True,"allowed_issues":["RAW_ARCHIVE_INCOMPLETE"],"accepted_by":"fixture"})):
            check["data_quality"]=policy
            config=root/(name+".json")
            config.write_text(json.dumps(check),encoding="utf-8")
            output=root/(name+"-result.json")
            result=subprocess.run([str(exe),"--config",str(config),"--out",str(output)],capture_output=True,timeout=45)
            answer=json.loads(output.read_text(encoding="utf-8"))
            if name!="accepted":
                assert result.returncode!=0 and "RAW_ARCHIVE_INCOMPLETE" in json.dumps(answer)
            else:
                quality=answer["data_quality"]
                assert result.returncode==0 and quality["status"]=="INCOMPLETE" and not quality["result_may_be_presented_as_complete"]
                assert quality["acceptance"]["accepted"] and quality["acceptance"]["incomplete_data_used"]
                observed=next(row for row in quality["issues"] if row["code"]=="RAW_ARCHIVE_INCOMPLETE")
                assert observed["archive_quality"]==archive and observed["dataset"]=="checked-history"
            evidence[name]=dict(returncode=result.returncode,quality=answer.get("data_quality",{}).get("status"))
    return evidence


if __name__=="__main__":
    parser=argparse.ArgumentParser(description=__doc__)
    parser.add_argument("exe",type=Path)
    parser.add_argument("fixture",type=Path)
    args=parser.parse_args()
    print(json.dumps(run(args.exe,args.fixture)))

