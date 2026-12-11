#!/usr/bin/env python3
"""Unit tests for the strict MCP tool-argument schema validator."""

from __future__ import annotations

import sys
import unittest
from pathlib import Path

MCP_DIR = Path(__file__).resolve().parent.parent
if str(MCP_DIR) not in sys.path:
    sys.path.insert(0, str(MCP_DIR))

from myrmeon_mcp_schema import SchemaViolation, validate  # noqa: E402


COMMAND_ID = {
    "type": "object",
    "properties": {
        "command_id": {
            "type": "string",
            "minLength": 8,
            "maxLength": 64,
            "pattern": "^[A-Za-z0-9][A-Za-z0-9._:-]{7,63}$",
        },
        "reason": {"type": "string", "maxLength": 10},
    },
    "required": ["command_id"],
    "additionalProperties": False,
}


class SchemaTest(unittest.TestCase):
    def test_valid_object(self):
        validate(COMMAND_ID, {"command_id": "cmd-0001"})

    def test_missing_required(self):
        with self.assertRaises(SchemaViolation):
            validate(COMMAND_ID, {})

    def test_unknown_field_rejected(self):
        with self.assertRaises(SchemaViolation):
            validate(COMMAND_ID, {"command_id": "cmd-0001", "scope": "control"})

    def test_pattern_enforced(self):
        with self.assertRaises(SchemaViolation):
            validate(COMMAND_ID, {"command_id": "bad id"})

    def test_bounds_enforced(self):
        with self.assertRaises(SchemaViolation):
            validate(COMMAND_ID, {"command_id": "c" * 100})
        with self.assertRaises(SchemaViolation):
            validate(COMMAND_ID, {"command_id": "cmd-0001", "reason": "x" * 11})

    def test_enum_and_nested(self):
        schema = {
            "type": "object",
            "properties": {
                "request": {
                    "type": "object",
                    "properties": {
                        "execution_scope": {
                            "type": "object",
                            "properties": {"product": {"type": "string", "enum": ["SPOT", "PERP"]}},
                            "required": ["product"],
                            "additionalProperties": False,
                        }
                    },
                    "required": ["execution_scope"],
                    "additionalProperties": False,
                }
            },
            "required": ["request"],
            "additionalProperties": False,
        }
        validate(schema, {"request": {"execution_scope": {"product": "SPOT"}}})
        with self.assertRaises(SchemaViolation):
            validate(schema, {"request": {"execution_scope": {"product": "FUTURES"}}})
        with self.assertRaises(SchemaViolation):
            validate(schema, {"request": {"execution_scope": {"product": "SPOT", "x": 1}}})

    def test_booleans_are_not_integers(self):
        schema = {"type": "object", "properties": {"n": {"type": "integer"}},
                  "required": ["n"], "additionalProperties": False}
        with self.assertRaises(SchemaViolation):
            validate(schema, {"n": True})


if __name__ == "__main__":
    unittest.main()
