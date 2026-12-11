"""Pure presentation helpers. No product imports, credentials, network or authoritative calculations.

These helpers format already-authorized values. They are not an access-control boundary.
The integrated backend must withhold data the caller may not read.
"""

from __future__ import annotations

import re
from decimal import ROUND_HALF_EVEN, Decimal, localcontext
from html import escape

_DECIMAL = re.compile(r"^[+-]?(?:0|[1-9]\d*)(?:\.\d+)?$")
_TONES = frozenset({"neutral", "blue", "green", "red", "amber", "violet"})


def decimal_value(value: str) -> Decimal:
    """Validate a bounded, finite canonical decimal string; reject JSON numbers/bools."""
    if not isinstance(value, str):
        raise TypeError(
            "Authoritative decimal fields must arrive as strings, never int/float/bool."
        )
    if len(value) > 80 or not _DECIMAL.fullmatch(value):
        raise ValueError(
            "Expected a bounded canonical decimal string without exponent or separators."
        )
    number = Decimal(value)
    if not number.is_finite():
        raise ValueError("Non-finite values cannot be displayed as ordinary money.")
    return number


def format_decimal(value: str, *, places: int | None = None, signed: bool = False) -> str:
    """Display rounding only; never persist this output to the ledger.

    With places=None, retain input scale. A nonzero value that rounds to zero
    uses '<threshold' text instead of silently displaying 0. Unknown is handled
    by metric_html, not coerced here. Unicode minus is a presentation convention.
    """
    number = decimal_value(value)
    if places is not None and (
        isinstance(places, bool) or not isinstance(places, int) or not 0 <= places <= 18
    ):
        raise ValueError("places must be an integer between 0 and 18, or None.")
    if places is None:
        exponent = number.as_tuple().exponent
        assert isinstance(exponent, int)  # decimal_value already rejects non-finite values.
        places = max(0, -exponent)
    with localcontext() as ctx:
        ctx.prec = 120
        quantum = Decimal(1).scaleb(-places)
        displayed = number.quantize(quantum, rounding=ROUND_HALF_EVEN)
    if number != 0 and displayed == 0:
        prefix = "−" if number < 0 else ("+" if signed else "")
        return prefix + "<" + format(quantum, f".{places}f")
    prefix = "−" if number < 0 else ("+" if signed and number > 0 else "")
    return prefix + format(abs(displayed), f",.{places}f")


def badge_html(label: str, tone: str = "neutral") -> str:
    """Escaped text and an allowlisted class. No HTML accepted from source fields."""
    if tone not in _TONES:
        raise ValueError(f"Unknown badge tone: {tone!r}")
    return f'<span class="myrmeon-badge myrmeon-{tone}">{escape(str(label))}</span>'


def metric_html(
    *,
    label: str,
    value: str | None,
    unit: str,
    scope: str,
    unavailable_reason: str | None = None,
    signed: bool = False,
    places: int | None = None,
    tone: str = "neutral",
) -> str:
    """Render a read-only value card. Supply an accessible evidence control separately."""
    if tone not in _TONES:
        raise ValueError("Unknown metric tone.")
    if not isinstance(unit, str) or not unit.strip():
        raise ValueError("A metric requires an explicit unit.")
    if value is None:
        if not unavailable_reason or not unavailable_reason.strip():
            raise ValueError("Missing values require a visible reason.")
        text = "—"
        detail = unavailable_reason
        tone = "neutral"
    else:
        text = format_decimal(value, places=places, signed=signed)
        detail = scope
    return (
        '<section class="myrmeon-card">'
        f'<div class="myrmeon-label">{escape(label)}</div>'
        f'<div class="myrmeon-value myrmeon-{tone}">{escape(text)} '
        f'<span class="myrmeon-unit">{escape(unit)}</span></div>'
        f'<div class="myrmeon-caption">{escape(detail)}</div>'
        "</section>"
    )
