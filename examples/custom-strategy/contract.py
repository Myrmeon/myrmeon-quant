"""Synthetic composition example. No account access, approval, launch or order I/O."""
import hashlib
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "tools" / "research"))
from myrmeon_export import export_native


def rules_for(language, registry, budget_buy, *, python_worker=False, process_sha256=None):
    """Bind the same numeric choice to a separately bounded demo buy and an exit."""
    def const(value):
        return dict(kind="CONST", value=value)

    def compare(left, op, value):
        return dict(kind="COMPARE", left=left, op=op, right=const(value))

    def both(*terms):
        return dict(kind="AND", items=list(terms))

    source = Path(__file__).with_name("inventory_target.py")
    if language == "RUST":
        definition = next(d for d in registry["strategies"]
                          if d["name"] == "inventory_target" and d["version"] == 1)
        digest = definition["source_sha256"]
    elif language == "PYTHON":
        digest = hashlib.sha256(source.read_bytes()).hexdigest()
    elif language == "RUST_PROCESS" and process_sha256:
        digest = process_sha256
    else:
        raise ValueError("Expected RUST, PYTHON or RUST_PROCESS with a staged executable digest")
    position = dict(kind="POSITION")
    requested = dict(kind="ECONOMIC", field="EXIT_REQUESTED")
    decide = dict(kind="CUSTOM_STRATEGY", name="inventory_target", version=1,
                  language=language, source_sha256=digest, outputs=["target"],
                  inputs=dict(bid=dict(kind="BEST_BID"), entry=const("0.4"),
                              exit=const("0.6"), size=const("1"), position=position))
    target = dict(kind="STRATEGY_OUTPUT", name="target")
    # target is a flag here. Only the separate BUY budget determines spending.
    # A budget buy can be acknowledged or UNKNOWN while settled inventory is zero.
    # Re-arm only after the signal clears. Never infer a failed buy from a flat book.
    clear = compare(dict(kind="ECONOMIC", field="CASH_RESERVED"), "EQ", "0")
    enter = both(compare(target, "GT", "0"), compare(position, "EQ", "0"), compare(requested, "EQ", "0"),
                 clear, compare(dict(kind="STATE", name="attempted", initial="0"), "EQ", "0"))
    exit_condition = both(compare(position, "GT", "0"), dict(kind="OR", items=[
        compare(requested, "EQ", "1"), compare(target, "EQ", "0")]))
    sell = dict(kind="PLACE_NATIVE", side="SELL", price=dict(kind="BEST_BID"),
                quantity=dict(kind="BASE_FREE"), native_order=dict(order_type="FAK"))
    rules = [dict(id="decide", when=dict(kind="ALWAYS"), action=decide),
             dict(id="enter", when=enter, action=budget_buy),
             dict(id="remember", when=enter, action=dict(kind="SET_STATE",name="attempted",value=const("1"))),
             dict(id="rearm", when=both(compare(target,"EQ","0"),clear),
                  action=dict(kind="SET_STATE",name="attempted",value=const("0"))),
             dict(id="exit", when=exit_condition, action=sell)]
    return export_native(source, rules) if language == "PYTHON" and not python_worker else rules
