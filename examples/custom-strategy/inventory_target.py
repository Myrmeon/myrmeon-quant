"""Inventory target for the synthetic Replay example."""
from decimal import Decimal


def on_event(frame):
    values = frame["inputs"]
    bid, position = Decimal(values["bid"]), Decimal(values["position"])
    entry, exit_price = Decimal(values["entry"]), Decimal(values["exit"])
    if entry >= exit_price or Decimal(values["size"]) <= 0 or position < 0:
        return {"target": None}
    if bid >= exit_price:
        return {"target": "0"}
    if position == 0 and bid <= entry:
        return {"target": values["size"]}
    return {"target": values["position"]}
