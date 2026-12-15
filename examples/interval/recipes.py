"""Generate example plans offline. No market data or engine code is imported."""
import json
from pathlib import Path
N = 10**9


def source(binding, role="read_only", unit="1", age=N, **kwargs):
    return dict(binding=binding, unit=unit, axis="event", role=role,
                max_age_ns=age, retention_ns=400*N, late_ns=10*N,
                capacity=100000, skew_ns=0) | kwargs


class Recipe:
    def __init__(self, seconds, period, inputs):
        self.nodes = []
        self.actions = []
        self.outputs = []
        self.plan = dict(schema="myrmeon-interval/1", session="example", clock=dict(
            start_ns=0, end_ns=seconds*N, period_ns=period, phase_ns=0,
            visibility="lt", late_budget_ns=period), sources=inputs, nodes=self.nodes,
            outputs=self.outputs, actions=self.actions)
        self.literals = {}

    def node(self, op, *args, name=None, **params):
        name = name or f"n{len(self.nodes)}"
        self.nodes.append(dict(id=name, op=op, args=list(args), **params))
        return name

    def const(self, value, unit="1"):
        key = (str(value), unit)
        if key not in self.literals:
            self.literals[key] = self.node("const", value=key[0], unit=unit)
        return self.literals[key]

    def chain(self, op, first, *rest):
        for item in rest:
            first = self.node(op, first, item)
        return first

    def volatility(self, count, lag):
        f = self.node
        grid = f("resample", input="x", step_ns=N, anchor="utc", bound="lt", lag_ns=lag, name="grid")
        dx = f("diff", grid, count=1, name="diff")
        sq = f("mul", dx, dx)
        mean = f("rolling_mean", sq, count=count)
        f("rolling_sum", sq, count=count, name="sum2")
        return f("hold", mean, name="ms")

    def action(self, group, target, cond, limit, confirm=2):
        self.actions.append(dict(group=group,target=target,condition=cond,limit=limit,
                                 confirm=confirm,cooldown_ns=0,attempts=1,shares="10"))


def demo():
    g = Recipe(1, N//10, {"x":source("venue-a/reference",unit="USD"),
                          "y":source("venue-b/ask","target","USD",N//4)})
    f = g.node
    a,b = [f("asof", input=k, bound="lt", name=k) for k in ("x","y")]
    spread = f("sub",a,b,name="spread")
    f("sqrt",g.volatility(3,0),name="rms")
    g.action("entry","y",f("ge",spread,g.const(2,"USD")),f("floor",a,g.const("0.01","USD")))
    g.outputs.extend(["x","y","spread","grid","diff","sum2","ms","rms"])
    g.plan["clock"].update(start_ns=4*N,end_ns=5*N)
    return g.plan


if __name__=="__main__":
    Path(__file__).with_name("dual.json").write_text(json.dumps(demo(),indent=2)+"\n",encoding="utf-8")
