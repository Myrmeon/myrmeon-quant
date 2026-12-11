#!/usr/bin/env python3
"""Strict JSON-Schema subset validator used to enforce the MCP tool contracts.

The low-level MCP Python SDK advertises a tool's ``inputSchema`` but does not enforce
it on the server side. This facade therefore validates every tool call itself against
its declared and advertised schema: ``additionalProperties: false`` everywhere, bounded
strings, allow-list patterns, enums, and bounded nested objects. Tool arguments can
never smuggle a path, credential, order quantity, order side, scope or approval.

Supported keywords: ``type`` (object/array/string/integer/number/boolean), ``properties``,
``required``, ``additionalProperties`` (false), ``items``, ``enum``, ``const``, ``oneOf``,
``minLength``, ``maxLength``, ``pattern``, ``minimum``, ``maximum``, ``minItems``,
``maxItems``, ``maxProperties``, ``description``/``title`` (ignored).
"""

from __future__ import annotations

import re
from typing import Any

_JSON_TYPES = {
    "object": dict,
    "array": list,
    "string": str,
    "integer": int,
    "number": (int, float),
    "boolean": bool,
    "null": type(None),
}


class SchemaViolation(ValueError):
    def __init__(self, path: str, message: str):
        super().__init__(f"{path}: {message}")
        self.path = path
        self.detail = message


def validate(schema: dict[str, Any], value: Any, path: str = "$") -> None:
    """Raise SchemaViolation on the first violation; return None when valid."""
    if "oneOf" in schema:
        matches = 0
        for variant in schema["oneOf"]:
            try:
                validate(variant, value, path)
            except SchemaViolation:
                continue
            matches += 1
        if matches != 1:
            raise SchemaViolation(path, "must match exactly one declared input form")
    expected = schema.get("type")
    if expected is not None:
        py_type = _JSON_TYPES.get(expected)
        if py_type is None:
            raise SchemaViolation(path, f"unsupported schema type {expected!r}")
        if expected == "integer":
            if not isinstance(value, int) or isinstance(value, bool):
                raise SchemaViolation(path, "expected an integer")
        elif expected == "number":
            if not isinstance(value, (int, float)) or isinstance(value, bool):
                raise SchemaViolation(path, "expected a number")
        elif expected == "boolean":
            if not isinstance(value, bool):
                raise SchemaViolation(path, "expected a boolean")
        elif not isinstance(value, py_type):
            raise SchemaViolation(path, f"expected {expected}")

    if "enum" in schema and value not in schema["enum"]:
        raise SchemaViolation(path, f"must be one of {schema['enum']!r}")
    if "const" in schema and value != schema["const"]:
        raise SchemaViolation(path, f"must equal {schema['const']!r}")

    if isinstance(value, str):
        if "minLength" in schema and len(value) < int(schema["minLength"]):
            raise SchemaViolation(path, f"shorter than {schema['minLength']} characters")
        if "maxLength" in schema and len(value) > int(schema["maxLength"]):
            raise SchemaViolation(path, f"longer than {schema['maxLength']} characters")
        if "pattern" in schema and re.fullmatch(schema["pattern"], value) is None:
            raise SchemaViolation(path, "does not match its allow-list pattern")

    if isinstance(value, (int, float)) and not isinstance(value, bool):
        if "minimum" in schema and value < schema["minimum"]:
            raise SchemaViolation(path, f"is below the minimum {schema['minimum']}")
        if "maximum" in schema and value > schema["maximum"]:
            raise SchemaViolation(path, f"is above the maximum {schema['maximum']}")

    if isinstance(value, list):
        if "minItems" in schema and len(value) < int(schema["minItems"]):
            raise SchemaViolation(path, f"has fewer than {schema['minItems']} items")
        if "maxItems" in schema and len(value) > int(schema["maxItems"]):
            raise SchemaViolation(path, f"has more than {schema['maxItems']} items")
        item_schema = schema.get("items")
        if isinstance(item_schema, dict):
            for index, item in enumerate(value):
                validate(item_schema, item, f"{path}[{index}]")

    if isinstance(value, dict):
        if "maxProperties" in schema and len(value) > int(schema["maxProperties"]):
            raise SchemaViolation(path, f"has more than {schema['maxProperties']} fields")
        properties = schema.get("properties", {})
        if not isinstance(properties, dict):
            raise SchemaViolation(path, "schema properties must be an object")
        for required in schema.get("required", []):
            if required not in value:
                raise SchemaViolation(path, f"missing required field {required!r}")
        if schema.get("additionalProperties") is False:
            for key in value:
                if key not in properties:
                    raise SchemaViolation(path, f"unexpected field {key!r}")
        for key, item in value.items():
            child = properties.get(key)
            if isinstance(child, dict):
                validate(child, item, f"{path}.{key}")
