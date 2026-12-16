"""Lower a deliberately small, auditable Python decision tree to native operands.

Use this in research before composition. The result contains ordinary IR only.
Never import an untrusted strategy. This exporter parses source text and does
not evaluate it. Dynamic code and libraries remain explicit Replay callbacks.
"""
import ast
import hashlib
import json
import re
from pathlib import Path


def _bad():
    raise ValueError("Unsupported portable Python expression. Use offline Replay or native rules")


def _compare(left, op, right):
    return dict(kind="COMPARE", left=left, op=op, right=right)


def _select(when, yes, no):
    return {"kind": "SELECT", "when": when, "then": yes, "else": no}


def _constant(node):
    if isinstance(node, ast.Constant) and type(node.value) in (int, str):
        if re.fullmatch(r"-?(?:0|[1-9][0-9]*)(?:[.][0-9]{1,8})?", str(node.value)):
            return dict(kind="CONST", value=str(node.value))
    _bad()


def export_native(source, rules):
    """Return ordered native rules for the Python on_event(frame) subset.

    Requires one source file with just an optional docstring, a Decimal import
    and one callback. Supports named decimal inputs, comparisons, and/or/not,
    early returns and a final return. Names are local, outputs are declarative.
    """
    raw = Path(source).read_bytes()
    spec = rules[0]["action"]
    if (spec.get("kind") != "CUSTOM_STRATEGY" or spec.get("language") != "PYTHON"
            or rules[0]["when"] != {"kind":"ALWAYS"} or len(rules)<2
            or set(spec) != {"kind","name","version","source_sha256","language","inputs","outputs"}
            or hashlib.sha256(raw).hexdigest() != spec["source_sha256"]):
        raise ValueError("Expected matching Python callback and source digest")
    inputs = spec["inputs"]
    outputs = spec["outputs"]
    if (not 1 <= len(inputs) <= 64 or not 1 <= len(outputs) <= 32 or len(set(outputs)) != len(outputs)
            or any(not re.fullmatch(r"[a-zA-Z0-9_-]{1,64}", k) for k in [*inputs, *outputs])):
        _bad()
    if len(raw)>65536:
        _bad()
    code = ast.parse(raw.decode("utf-8-sig")).body
    if code and isinstance(code[0],ast.Expr) and isinstance(code[0].value,ast.Constant) and isinstance(code[0].value.value,str):
        code = code[1:]
    if (len(code)!=2 or not isinstance(code[0],ast.ImportFrom) or code[0].module!="decimal"
            or code[0].level or [(a.name,a.asname) for a in code[0].names]!=[("Decimal",None)]
            or not isinstance(code[1],ast.FunctionDef) or code[1].decorator_list or code[1].name!="on_event"
            or ast.unparse(code[1].args)!="frame"):
        _bad()
    statements = list(code[1].body)
    locals_ = {}
    aliases = set()

    def input_key(node):
        if isinstance(node,ast.Subscript) and isinstance(node.slice,ast.Constant):
            if isinstance(node.value,ast.Name) and node.value.id in aliases and node.slice.value in inputs:
                return inputs[node.slice.value]
        _bad()

    def numeric(node):
        if isinstance(node,ast.Name) and node.id in locals_:
            return locals_[node.id]
        if (isinstance(node,ast.Call) and isinstance(node.func,ast.Name) and node.func.id=="Decimal"
                and not node.keywords and len(node.args)==1):
            arg=node.args[0]
            return input_key(arg) if isinstance(arg,ast.Subscript) else _constant(arg)
        if isinstance(node,ast.Constant) and type(node.value)==int:
            return _constant(node)
        _bad()

    def predicate(node):
        if isinstance(node,ast.BoolOp):
            return dict(kind="AND" if isinstance(node.op,ast.And) else "OR",items=[predicate(n) for n in node.values])
        if isinstance(node,ast.UnaryOp) and isinstance(node.op,ast.Not):
            return dict(kind="NOT",item=predicate(node.operand))
        if isinstance(node,ast.Compare) and len(node.ops)==1:
            op={ast.Eq:"EQ",ast.Lt:"LT",ast.LtE:"LE",ast.Gt:"GT",ast.GtE:"GE"}.get(type(node.ops[0]))
            if op:
                return _compare(numeric(node.left),op,numeric(node.comparators[0]))
        _bad()

    while statements and isinstance(statements[0],ast.Assign):
        s=statements.pop(0)
        if len(s.targets)!=1:
            _bad()
        left,right=s.targets[0],s.value
        if isinstance(left,ast.Tuple) and isinstance(right,ast.Tuple) and len(left.elts)==len(right.elts):
            pairs=[(n,numeric(v)) for n,v in zip(left.elts,right.elts)]
        elif isinstance(left,ast.Name) and isinstance(right,ast.Subscript) and ast.unparse(right)=="frame['inputs']":
            pairs=[(left,None)]
        else:
            pairs=[(left,numeric(right))]
        for symbol,value in pairs:
            if not isinstance(symbol,ast.Name) or symbol.id in {*aliases,*locals_,"frame","Decimal"}:
                _bad()
            if value is None:
                aliases.add(symbol.id)
            else:
                locals_[symbol.id]=value

    def returned(node):
        if not isinstance(node,ast.Return) or not isinstance(node.value,ast.Dict):
            _bad()
        values={}
        for k,v in zip(node.value.keys,node.value.values):
            if not isinstance(k,ast.Constant) or k.value not in outputs or k.value in values:
                _bad()
            if isinstance(v,ast.Constant) and v.value is None:
                values[k.value]=None
            elif isinstance(v,ast.Constant) and type(v.value)==str:
                values[k.value]=_constant(v)
            else:
                values[k.value]=input_key(v)
        if set(values)!=set(outputs):
            _bad()
        return values

    if not 1 <= len(statements) <= 12:
        _bad()
    values=returned(statements.pop())
    for statement in reversed(statements):
        if not isinstance(statement,ast.If) or statement.orelse or len(statement.body)!=1:
            _bad()
        yes=returned(statement.body[0])
        cond=predicate(statement.test)
        values={k:_select(cond,yes[k],values[k]) for k in outputs}
    # The callback is skipped when any mandatory input is unknown, even an
    # input that is unused on the branch selected by this tick.
    visible=dict(kind="AND",items=[_compare(v,"EQ",v) for v in inputs.values()])
    def expand(node):
        if isinstance(node,dict):
            if node.get("kind")=="CUSTOM_STRATEGY":
                _bad()
            if node.get("kind")=="STRATEGY_OUTPUT":
                if set(node)!={"kind","name"} or node["name"] not in values:
                    _bad()
                return _select(visible,values[node["name"]],None)
            return {k:expand(v) for k,v in node.items()}
        if isinstance(node,list):
            return [expand(x) for x in node]
        return node
    native=expand(rules[1:])
    if len(json.dumps(native))>400000:
        _bad()
    return native
