#!/usr/bin/env python3
import unittest

from check_api_break import breaks


def spec(req, resp):
    body = lambda s: {"content": {"application/json": {"schema": s}}}
    return {"paths": {"/a": {"post": {"requestBody": body(req), "responses": {"200": body(resp)}}}}}


OBJ = {"type": "object", "properties": {"a": {"type": "string", "enum": ["x", "y"]}, "b": {"type": "string"}}, "required": ["a"]}


class Break(unittest.TestCase):
    def test_same(self):
        self.assertEqual(breaks(spec(OBJ, OBJ), spec(OBJ, OBJ)), [])

    def test_breaks(self):
        cases = {
            "removed": {**OBJ, "properties": {"a": OBJ["properties"]["a"]}},
            "enum": {**OBJ, "properties": {"a": {"type": "string", "enum": ["x"]}, "b": {}}},
        }
        for name, new in cases.items():
            self.assertTrue(breaks(spec(OBJ, OBJ), spec(OBJ, new)), name)

    def test_request_required(self):
        new = {**OBJ, "required": ["a", "b"]}
        self.assertTrue(breaks(spec(OBJ, OBJ), spec(new, OBJ)))
        self.assertFalse(breaks(spec(OBJ, OBJ), spec(OBJ, new)))

    def test_parameter_became_required(self):
        def with_param(required):
            d = spec(OBJ, OBJ)
            d["paths"]["/a"]["post"]["parameters"] = [{"name": "q", "in": "query", "required": required}]
            return d
        self.assertTrue(breaks(with_param(False), with_param(True)))
        self.assertFalse(breaks(with_param(True), with_param(False)))

    def test_schema_components(self):
        def comp(s):
            return {"components": {"schemas": {"S": s}}}
        self.assertTrue(breaks(comp(OBJ), comp({**OBJ, "properties": {"a": OBJ["properties"]["a"]}})))
        self.assertTrue(breaks(comp(OBJ), comp({**OBJ, "required": ["a", "b"]})))
        self.assertTrue(breaks(comp(OBJ), comp({**OBJ, "properties": {"a": {"type": "string", "enum": ["x"]}, "b": {}}})))
        self.assertTrue(breaks(comp(OBJ), {"components": {"schemas": {}}}))
        self.assertEqual(breaks(comp(OBJ), comp(OBJ)), [])

    def test_additions_are_fine(self):
        new = {**OBJ, "properties": {**OBJ["properties"], "c": {}}}
        new["properties"]["a"] = {"type": "string", "enum": ["x", "y", "z"]}
        self.assertEqual(breaks(spec(OBJ, OBJ), spec(new, new)), [])


if __name__ == "__main__":
    unittest.main()
