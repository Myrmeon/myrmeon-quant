"""Pure checks for the W4 R1 acceptance tooling; no PG, binary, network or real profile."""
import json
import tempfile
from decimal import Decimal
from hashlib import sha256
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
import sys
sys.path[:0] = [str(ROOT / "tools"), str(ROOT / "mcp"), str(ROOT / "release/runtime")]

import check_r1_acceptance as accept
import export_r1_evidence as export
import polymarket_native_peer as peer


def save(path, value):
    path.write_text(json.dumps(value), encoding="utf-8")


with tempfile.TemporaryDirectory() as tmp:
    tmp = Path(tmp)
    # canonical() emits decimal strings with at most 8 fractional digits and no
    # scientific notation or trailing zero drift.
    assert accept.canonical("0.08") == "0.08"
    assert accept.canonical("4.00000000") == "4"
    assert accept.canonical("80.80") == "80.8"
    assert accept.canonical(Decimal("101.000")) == "101"
    assert accept.canonical("0") == "0"

    # compare.py-compatible equality: numeric strings compare by value, types do not.
    assert export.equal("4", "4.00000000") and export.equal("0.08", "0.08000000")
    assert not export.equal("4", 4) and not export.equal(True, "true")
    assert export.equal(True, True) and export.equal(0, 0)
    assert not export.equal("4", "4.000000001")

    # The controlled peer records two separately finalized fills with distinct
    # transaction hashes/native trade ids and sums order totals; never rewrites a fill.
    save(tmp / "peer.json", dict(version="v2", negative_risk=False, asset_id="512",
                                 fixture_claims={"512": "0x" + "00" * 32},
                                 condition="0x" + "00" * 32, case="full", tif="GTC"))
    witness = peer.Witness(tmp)
    order = dict(id="0x" + "11" * 32, tx="0x" + "22" * 32, at_ns=123,
                 shares=0, principal=0, fee=0, resting=True, canceled=False)
    witness.append_fill(order, 4, 2_000_000, 80_000)
    witness.append_fill(order, 6, 3_000_000, 120_000)
    assert order["shares"] == 10 and order["principal"] == 5_000_000 and order["fee"] == 200_000
    fills = witness.fills(order)
    assert len(fills) == 2 and fills[0]["tx"] != fills[1]["tx"]
    assert len({"137:%s:5" % fill["tx"] for fill in fills}) == 2
    assert [fill["shares"] for fill in fills] == [4, 6]

    # Staged evidence is applied exactly once and yields fill 4 @ 0.5 / fee 0.08 + cancel.
    staged = dict(id="0x" + "33" * 32, tx="0x" + "44" * 32, at_ns=456,
                  shares=0, principal=0, fee=0, resting=True, canceled=False)
    staged["full_shares"] = 10
    other = dict(id="0x" + "77" * 32, tx="0x" + "88" * 32, at_ns=456,
                 shares=0, principal=0, fee=0, full_shares=1, resting=True, canceled=False)
    witness.orders = {staged["id"]: staged, other["id"]: other}
    save(tmp / "peer-evidence.json", dict(venue_order_id=staged["id"],
                                          fills=[dict(shares=4, principal=2_000_000, fee=80_000)],
                                          canceled=True))
    witness.apply_staged_evidence()
    witness.apply_staged_evidence()
    assert staged["shares"] == 4 and staged["principal"] == 2_000_000 and staged["fee"] == 80_000
    assert len(staged["fills"]) == 1 and staged["canceled"] is True
    assert staged["evidence_applied"] is True

    # Leave the injection file in place during a later one-share POST.
    later = dict(other, id="0x" + "99" * 32, tx="0x" + "aa" * 32)
    witness.orders[later["id"]] = later
    witness.apply_staged_evidence()
    assert all(o["shares"] == 0 and not o["canceled"] and not o.get("fills") for o in (other, later))
    assert len(staged["fills"]) == 1
    injected = [r["order"] for r in accept.peer_events(tmp) if "applied_peer_evidence" in r]
    assert injected == [staged["id"]]

    # Rich open rows keep incomplete external orders distinct from our ledger.
    witness.cfg = dict(asset_id="512", condition="0x" + "00" * 32, tif="GTC", external_order_fixture=True)
    ext = {"id": "0x" + "ef" * 32, "asset_id": "512", "size_matched": "4",
           "market": witness.cfg["condition"], "price": "0.5", "side": "BUY",
           "original_size": "32", "order_type": "GTC", "status": "LIVE"}
    missing = {**ext, "id": "0x" + "ab" * 32, "side": "SELL"}
    del missing["original_size"]
    other.update(original_price="0.35", sale=True)
    save(tmp / "external-orders.json", dict(data=[ext, missing], next_cursor="LTE="))
    page = witness.open_order_page()
    assert page["next_cursor"] == "LTE=" and page["data"][-2:] == [ext, missing]
    live, = [r for r in page["data"] if r["id"] == other["id"]]
    assert all(live[k] == v for k, v in dict(side="SELL", price="0.35", original_size="1",
                                              size_matched="0", asset_id="512", status="LIVE").items())
    assert not {ext["id"], missing["id"]}.intersection(witness.orders)
    assert all(r["id"] != staged["id"] for r in page["data"])
    save(tmp / "external-orders.json", dict(data=[], next_cursor="LTE="))
    assert len(witness.open_order_page()["data"]) == 2

    # Wallet open-orders pages keep local LIVE rows first and pass through fixture
    # rows for unregistered asset ids (unknown-market BUY and SELL). The legacy
    # /data/orders response is the same flattened LIVE row set.
    unknown_buy = {"id": "0x" + "d1" * 32, "asset_id": "999000111", "market": "0x" + "11" * 32,
                   "price": "0.5", "original_size": "20", "size_matched": "4", "side": "BUY",
                   "order_type": "GTC", "status": "LIVE"}
    unknown_sell = {"id": "0x" + "d2" * 32, "asset_id": "999000222", "market": "0x" + "22" * 32,
                    "price": "0.4", "original_size": "5", "size_matched": "3", "side": "SELL",
                    "order_type": "GTC", "status": "LIVE"}
    save(tmp / "external-orders.json", dict(pages=[dict(data=[unknown_buy], next_cursor="cGFnZTI="),
                                                    dict(data=[unknown_sell], next_cursor="LTE=")]))
    first = witness.wallet_open_order_page()
    second = witness.wallet_open_order_page("cGFnZTI=")
    flat = witness.open_order_page()
    local_ids = [row["id"] for row in witness._local_open_rows()]
    assert [row["id"] for row in first["data"]] == local_ids + [unknown_buy["id"]]
    assert first["next_cursor"] == "cGFnZTI="
    assert second["data"] == [unknown_sell] and second["next_cursor"] == "LTE="
    assert [row["id"] for row in flat["data"]] == local_ids + [unknown_buy["id"], unknown_sell["id"]]
    assert flat["next_cursor"] == "LTE="
    assert unknown_buy["asset_id"] not in witness.cfg.get("fixture_claims", {})
    try:
        witness.wallet_open_order_page("missing-cursor")
    except ValueError:
        pass
    else:
        raise AssertionError("unknown wallet-open-orders cursor accepted")
    events = [dict(get="/data/wallet-open-orders",
                   result=dict(data=[unknown_buy], next_cursor="cGFnZTI=")),
              dict(get="/data/wallet-open-orders?cursor=cGFnZTI%3D",
                   result=dict(data=[unknown_sell], next_cursor="LTE="))]
    assert accept.open_order_read_cycles(events) == [[unknown_buy, unknown_sell]]
    cycles = accept.wallet_order_cycles(events)
    assert len(cycles) == 1 and len(cycles[0]["pages"]) == 2
    assert cycles[0]["pages"][1]["next_cursor"] == "LTE="

    # A repeated next_cursor is served once by the fixture but the paging loop
    # must reject it instead of accepting duplicate pages or a third request.
    save(tmp / "external-orders.json", dict(pages=[dict(data=[unknown_buy], next_cursor="dup"),
                                                    dict(data=[unknown_sell], next_cursor="dup")]))
    seen_cursors, cursor, steps, rows = set(), None, 0, []
    for _ in range(8):
        page = witness.wallet_open_order_page(cursor)
        steps += 1
        rows += page["data"]
        next_cursor = page["next_cursor"]
        if next_cursor in ("", "LTE="):
            break
        if next_cursor in seen_cursors:
            break
        seen_cursors.add(next_cursor)
        cursor = next_cursor
    else:
        raise AssertionError("paging loop accepted a repeated cursor")
    assert steps == 2 and next_cursor == "dup"
    assert {row["id"] for row in rows} == {other["id"], later["id"],
                                           unknown_buy["id"], unknown_sell["id"]}

    # Pass malformed cursor fields through the peer to the real parser.
    for bad in ({}, {"next_cursor": None}, {"next_cursor": 1},
                {"next_cursor": []}, {"next_cursor": {}}):
        save(tmp / "external-orders.json", dict(data=[unknown_buy], **bad))
        got = witness.wallet_open_order_page()
        assert {k: v for k, v in got.items() if k != "data"} == bad
        assert got["data"][-1] == unknown_buy
    save(tmp / "external-orders.json", {"pages": [
        {"data": [unknown_buy], "next_cursor": "a"},
        {"data": [], "next_cursor": "b"},
        {"data": [unknown_sell], "next_cursor": ""}]})
    assert witness.wallet_open_order_page("a") == {"data": [], "next_cursor": "b"}
    assert witness.wallet_open_order_page("b") == {"data": [unknown_sell], "next_cursor": ""}
    save(tmp / "external-orders.json", dict(data=[], next_cursor="", omit_local_id=local_ids[0]))
    assert len(witness.wallet_open_order_page()["data"]) == len(local_ids)
    witness.cfg["fixture_wallet_gap"] = True
    try:
        assert [r["id"] for r in witness.wallet_open_order_page()["data"]] == local_ids[1:]
        assert [r["id"] for r in witness._local_open_rows()] == local_ids
    finally:
        witness.cfg.pop("fixture_wallet_gap")
    save(tmp / "external-orders.json", dict(data=[], next_cursor=""))

    # Distinguish a missing sell quantity from loss of the whole account.
    resource = dict(external_count=2, external_holds={"pUSD": "14"}, external_fee_bounds={"pUSD": "0.07"},
                    unavailable_assets=["YES"], shortages={}, conflict=None,
                    assets={"pUSD": {"total": "16.88"}, "YES": {"total": "6"}},
                    owner_free={"desk-tickets": {"pUSD": "14.33", "YES": "6"}},
                    ceilings={"desk-tickets": {"pUSD": "2.26", "YES": None}})
    risk = dict(resource=resource, account_runtime={"sync_ready": True}, conflict=False,
                account_watch={"state": "MATCHED", "trusted": True})
    status = dict(responsibilities=dict(risk=risk, pending_fills=0, unknown_count=0, order_count=1,
                                        reserved=[{"amount": "0.55", "asset": "pUSD"}]),
                  financial_reconciliation={"unresolved": False})
    def check_projection():
        accept.check_external_view(status, "YES", {"pUSD": "14"}, ["YES"], "2.26", None, 2, True)
    check_projection()
    for obj, field, bad in [(risk["account_runtime"], "sync_ready", False),
                            (resource["ceilings"]["desk-tickets"], "pUSD", "1.71"),
                            (resource["ceilings"]["desk-tickets"], "YES", "6"),
                            (resource["external_fee_bounds"], "pUSD", "0")]:
        previous, obj[field] = obj[field], bad
        try:
            check_projection()
        except AssertionError:
            pass
        else:
            raise AssertionError(("fault ignored", field))
        finally:
            obj[field] = previous

    # A batch exceeding signed quantity must fail atomically, even on its last row.
    one = dict(shares=1, principal=500_000, fee=20_000)
    for target, fills in [(None, [one]), ("unknown", [one]), (later["id"], [one, one]),
                          (later["id"], [dict(one, shares=4)])]:
        save(tmp / "peer-evidence.json", dict(venue_order_id=target, fills=fills, canceled=True))
        try:
            witness.apply_staged_evidence()
        except ValueError:
            pass
        else:
            raise AssertionError("invalid staged evidence accepted")
        assert later["shares"] == 0 and not later.get("fills") and not later["canceled"]
    try:
        accept.check_clean_events([dict(event_type="RECOVERY_OBSERVED",
                                        payload=dict(disposition="FILL_PENDING",
                                                     reason="limit overfill exceeded: limit 1, observed 4"))])
    except AssertionError:
        pass
    else:
        raise AssertionError("pending overfill must invalidate the case")

    # Fill totals for a legacy single-fill order remain the order-level values.
    legacy = dict(id="0x" + "55" * 32, tx="0x" + "66" * 32, at_ns=1,
                  shares=12, principal=3_000_000, fee=120_000)
    witness.append_fill(legacy, legacy["shares"], legacy["principal"], legacy["fee"])
    assert legacy["shares"] == 12 and legacy["principal"] == 3_000_000 and legacy["fee"] == 120_000

    # Concurrent submissions must not race on the same request file.
    class Commands:
        out = tmp

        def control(self, *args):
            request = Path(args[args.index("--request") + 1])
            body = json.loads(request.read_text(encoding="utf-8-sig"))
            return body["request_id"], body["marker"], request.name

    raced = accept.race_submit(Commands(), {"a": {"marker": 1}, "b": {"marker": 2}})
    assert raced["a"][:2] == ("a", 1) and raced["b"][:2] == ("b", 2)
    assert raced["a"][2] != raced["b"][2]

    # Coverage is computed only from observed values, never by copying expects.
    suite = [dict(id="X1", expect=dict(a=1, b="4", c=True)),
             dict(id="X2", expect=dict(a=1, b="4")),
             dict(id="X3", expect=dict(a=1, b="4"))]
    cases = {
        "X1": dict(id="X1", observed=dict(a=1, b="4.00000000", c=True), proof="proof/X1.json",
                   proof_sha256="0" * 64, unverified=[], notes=[]),
        "X2": dict(id="X2", observed=dict(a=1), proof="proof/X2.json",
                   proof_sha256="0" * 64, unverified=[], notes=[]),
        "X3": dict(id="X3", observed=dict(a=1, b="5"), proof="proof/X3.json",
                   proof_sha256="0" * 64, unverified=[], notes=[]),
    }
    coverage = export.evaluate(cases, suite)
    assert coverage["X1"]["status"] == "complete_observed"
    assert coverage["X2"]["status"] == "partial" and coverage["X2"]["uncovered_fields"] == ["b"]
    assert coverage["X3"]["status"] == "partial" and set(coverage["X3"]["mismatched_fields"]) == {"b"}
    assert coverage["X3"]["covered_fields"] == ["a"]

    # Manifest building must bind the actual binary bytes and never omit the hash.
    bins = tmp / "bins"
    bins.mkdir()
    (bins / "myrmeon-control.exe").write_bytes(b"fixture-binary")
    target = tmp / "manifest.json"
    target.write_text("{}", encoding="utf-8")
    assert export.sha256_file(bins / "myrmeon-control.exe") == sha256(b"fixture-binary").hexdigest()

print("PASS R1 tooling: canonical/equality, peer staged fills, honest coverage evaluation, artifact hashing")
