"""Synthetic Polymarket native CLOB/chain witnesses. Use only disposable local services."""
import argparse
import asyncio
from pathlib import Path
import sys
import tempfile

from check_supervised_execution import ROOT, database, read, save
from check_polymarket_budget_service import case

async def main(args, root):
    execution=read(ROOT/"examples/manual-live/polymarket-single.synthetic.json")["execution"]
    market=execution["market"]
    save(root/"scope-and-public-reads.json",dict(markets=dict(v2=dict(
        source="sample.json",id=market["id"],condition=market["conditionId"],selected=execution["asset_id"]))))
    save(root/"sample.json",dict(markets=[market]))
    args.examples=args.bin_dir/"examples"
    args.pg_config=root/"test.json"
    args.eth_python=Path(sys.executable)
    args.wallet_type="EOA"
    args.market_data=root
    languages = ["graph", "RUST", "PYTHON"]
    if args.rust_process:
        languages.append("RUST_PROCESS")
    for language in languages:
        args.strategy_language=language
        args.out=root/language
        args.out.mkdir()
        for scenario in ("roundtrip","crash-before-response","partial-lost-response"):
            result=await case(args,"v2",scenario)
            print(language,scenario,result["post_count"],result["qty"],result["fee_pusd"],result["status"],flush=True)

if __name__=="__main__":
    if not __debug__:
        raise SystemExit('Run without -O. This fixture requires assertions.')
    parser=argparse.ArgumentParser()
    parser.add_argument("--bin-dir",type=Path,required=True)
    parser.add_argument("--pg-bin",type=Path,required=True)
    parser.add_argument("--rust-process",type=Path,help="Also run the synthetic inventory_target v1 executable")
    args=parser.parse_args()
    args.bin_dir=args.bin_dir.resolve()
    with tempfile.TemporaryDirectory(prefix="pm-") as tmp:
        root=Path(tmp)
        with database(root,args.pg_bin):
            asyncio.run(main(args,root))
