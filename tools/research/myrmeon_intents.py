"""Compile a small, explicit custom strategy menu into existing native IR rules.

The menu is a contract-authoring helper. Only the reviewed IR, execution binding,
account and native risk limits confer authority. No account or transport I/O.
"""
from copy import deepcopy
from decimal import Decimal
import re


def _number(value):
    if not isinstance(value, str) or not re.fullmatch(r"-?[0-9]{1,11}(?:\.[0-9]{1,8})?", value):
        raise ValueError("expected a fixed-point decimal string with at most eight places")
    n = Decimal(value)
    if abs(n) > Decimal("92233720368.54775807"):
        raise ValueError("out of native quantity/price range")
    return n


def _const(value):
    return dict(kind="CONST", value=str(value))


def _cmp(left, op, right):
    return dict(kind="COMPARE", left=left, op=op,
                right=right if isinstance(right, dict) else _const(right))


def _between(value, low, high):
    return [_cmp(value, "GE", low), _cmp(value, "LE", high)]


def _econ(field):
    return dict(kind="ECONOMIC", field=field)


def _target(quantity):
    return dict(kind="TARGET_POSITION_IOC", quantity=quantity, price_offset_bps=0)


def _check(product, item):
    keys = {"name", "code", "kind", "max_amount"}
    op = item.get("kind")
    if op not in ("TARGET_POSITION", "REDUCE", "CLOSE", "PLACE"):
        raise ValueError(f"unsupported intent {op!r}, including cancel/replace")
    if op == "PLACE":
        keys.update(("min_price", "max_price", "side", "tif", "unit"))
    if keys != item.keys():
        raise ValueError(f"{op} requires exactly {sorted(keys)}")
    if (type(item["code"]) is not int or not 1 <= item["code"] <= 65535
            or not isinstance(item["name"], str)
            or not re.fullmatch("[a-z][a-z0-9_]{0,47}", item["name"])
            or item["name"] == "hold" or _number(item["max_amount"]) <= 0):
        raise ValueError("invalid intent name, positive code or amount cap")
    prediction = product == "PREDICTION_CLAIM"
    if op == "PLACE":
        low, high = _number(item["min_price"]), _number(item["max_price"])
        if not 0 < low <= high or (prediction and high >= 1):
            raise ValueError("invalid price bounds")
        if item["side"] not in ("BUY", "SELL"):
            raise ValueError("invalid side")
        tifs = ("FAK", "FOK") if prediction else ("IOC", "FOK")
        if item["tif"] not in tifs:
            raise ValueError(f"expected one of {tifs}")
        unit = "TOTAL_PUSD" if prediction and item["side"] == "BUY" else "QUANTITY"
        if item["unit"] != unit:
            raise ValueError(f"expected {unit} for {product} {item['side']}")
    elif prediction and op != "CLOSE":
        raise ValueError("use an explicit PLACE budget buy or share sell for prediction claims")


class IntentMenu:
    """One named choice per decision. All numeric values use decimal strings.

    Code 0 is hold. Intent codes are explicit, stable across menu reordering,
    and must be unique in one program. Use rules() when composing the contract.
    Python callbacks can use emit(), Rust processes return the same three fields.
    """
    outputs = ("intent", "amount", "price")

    def __init__(self, product, actions):
        if product not in ("SPOT", "PERP", "PREDICTION_CLAIM"):
            raise ValueError("unsupported execution product")
        if not isinstance(actions, list) or not 1 <= len(actions) <= 32:
            raise ValueError("expected 1..32 named actions")
        self.product = product
        self._actions = {}
        codes = set()
        for action in deepcopy(actions):
            if not isinstance(action, dict):
                raise ValueError("expected an action object")
            _check(product, action)
            if action["name"] in self._actions or action["code"] in codes:
                raise ValueError("duplicate intent name or code")
            self._actions[action["name"]] = action
            codes.add(action["code"])

    def emit(self, name="hold", *, amount="0", price="0"):
        """Encode one choice. Dynamic inventory conditions run in the native IR."""
        n, p = _number(amount), _number(price)
        if name == "hold":
            if n or p:
                raise ValueError("hold takes no amount or price")
            return dict(intent="0", amount="0", price="0")
        if name not in self._actions:
            raise ValueError(f"undeclared intent {name!r}")
        item = self._actions[name]
        op = item["kind"]
        if (abs(n) > _number(item["max_amount"])
                or (op == "CLOSE" and n)
                or (op in ("REDUCE", "PLACE") and n <= 0)
                or (n < 0 and self.product != "PERP")):
            raise ValueError("invalid amount for declared intent")
        if op == "PLACE":
            if not _number(item["min_price"]) <= p <= _number(item["max_price"]):
                raise ValueError("limit price outside the approved range")
        elif p:
            raise ValueError("only PLACE accepts a limit price")
        return dict(intent=str(item["code"]), amount=amount, price=price)

    def rules(self, custom_action):
        """Return the full rule list. Never add capabilities or alter the caller's spec."""
        spec = deepcopy(custom_action)
        if (spec.get("kind") != "CUSTOM_STRATEGY"
                or spec.get("language") not in ("PYTHON", "RUST_PROCESS", "RUST")
                or ("outputs" in spec and spec["outputs"] != list(self.outputs))):
            raise ValueError("expected a compatible CUSTOM_STRATEGY action")
        spec["outputs"] = list(self.outputs)
        rules = [dict(id="custom", when=dict(kind="ALWAYS"), action=spec)]
        for item in self._actions.values():
            rules.extend(self._compile(item))
        return rules

    def _compile(self, item):
        selector, amount, price = [dict(kind="STRATEGY_OUTPUT", name=k) for k in self.outputs]
        op, cap = item["kind"], item["max_amount"]
        pos, free = dict(kind="POSITION"), dict(kind="BASE_FREE")
        # A callback need not use the SDK. Check every consequential field again in
        # the engine, and never assume a pending/unknown order has failed.
        guards = [_cmp(selector, "EQ", item["code"]),
                  _cmp(_econ("OPEN_ORDER_QUANTITY"), "EQ", 0),
                  _cmp(_econ("PROJECTED_POSITION"), "EQ", pos),
                  _cmp(_econ("CASH_RESERVED"), "EQ", 0)]
        if op != "PLACE":
            guards.append(_cmp(price, "EQ", 0))

        def rule(action, *conditions, suffix=""):
            return dict(id="intent_" + item["name"] + suffix,
                        when=dict(kind="AND", items=guards + list(conditions)), action=action)

        if op == "TARGET_POSITION":
            low = "-" + cap if self.product == "PERP" else "0"
            delta = dict(kind="CALC", op="SUB", left=amount, right=pos)
            # Limit both absolute target and single-step quantity. A reversal
            # must pass through flat in a separate confirmed decision.
            guards.extend(_between(amount, low, cap))
            guards.extend(_between(delta, "-" + cap, cap))
            same_side = dict(kind="OR", items=[
                dict(kind="AND", items=[_cmp(pos, op, 0), _cmp(amount, op, 0)])
                for op in ("GE", "LE")])
            yield rule(_target(amount), same_side)
        elif op == "CLOSE":
            guards.append(_cmp(amount, "EQ", 0))
            guards.extend(_between(pos, "-" + cap if self.product == "PERP" else "0", cap))
            if self.product == "PREDICTION_CLAIM":
                yield rule(dict(kind="SELL_ALL_IOC", price_offset_bps=0),
                           _cmp(pos, "GT", 0), _cmp(pos, "EQ", free))
            else:
                yield rule(_target(_const(0)))
        elif op == "REDUCE":
            guards.extend([_cmp(amount, "GT", 0), _cmp(amount, "LE", cap)])
            yield rule(_target(dict(kind="CALC", op="SUB", left=pos, right=amount)),
                       _cmp(pos, "GE", amount), suffix="_long")
            if self.product == "PERP":
                yield rule(_target(dict(kind="CALC", op="ADD", left=pos, right=amount)),
                           _cmp(pos, "LE", dict(kind="CALC", op="SUB", left=_const(0), right=amount)),
                           suffix="_short")
        else:
            guards.extend([_cmp(amount, "GT", 0), _cmp(amount, "LE", cap)])
            guards.extend(_between(price, item["min_price"], item["max_price"]))
            if item["side"] == "SELL" and self.product != "PERP":
                guards.extend([_cmp(free, "GE", amount), _cmp(pos, "GE", amount)])
            terms = (dict(order_type=item["tif"]) if self.product == "PREDICTION_CLAIM"
                     else dict(order_type="LIMIT", time_in_force=item["tif"]))
            size = "total_pusd" if item["unit"] == "TOTAL_PUSD" else "quantity"
            yield rule(dict(kind="PLACE_NATIVE", side=item["side"], price=price,
                            native_order=terms, **{size: amount}))
