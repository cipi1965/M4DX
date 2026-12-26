#!/usr/bin/env python3
# SPDX-License-Identifier: LGPL-3.0-or-later
"""Tests of tools/check-flags.py on small made-up trees. Run: python3 tools/test_check_flags.py"""
import importlib.util
import tempfile
import unittest
from pathlib import Path

spec = importlib.util.spec_from_file_location("check_flags", Path(__file__).with_name("check-flags.py"))
cf = importlib.util.module_from_spec(spec)
spec.loader.exec_module(cf)

RUST = '''
// "M4DX_IN_A_COMMENT"
/* getenv("M4DX_IN_A_BLOCK") */
const Q: char = '"';
fn a() { std::env::var("M4DX_DIRECT"); on("M4DX_HELPER"); let url = "http://x"; on("M4DX_AFTER_URL"); }
fn b() { eprintln!("m4dx: M4DX_ONLY_A_MESSAGE is wrong"); *V.get_or_init(|| flag("M4DX_STAR")); }
'''
CPP = '#define FLAG(n) std::getenv(n)\nstatic bool on = FLAG("M4DX_MACRO"); /* it\'s */ bool b = FLAG("M4DX_SECOND");\n'
PATCH = '+++ b/x.cpp\n+  getenv("M4DX_PATCHED");\n-  getenv("M4DX_REMOVED");\n   getenv("M4DX_CONTEXT");\n'
FLAGS = ["DIRECT", "HELPER", "AFTER_URL", "STAR", "MACRO", "SECOND"]


class CheckFlags(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.root = Path(self.tmp.name)
        self.write("src/a.rs", RUST)
        self.write("src/b.cpp", CPP)
        self.write("tools/dxilconv/x.patch", PATCH)
        self.doc()
        for table in ("NOT_FLAGS", "BUILT"):
            old = getattr(cf, table)
            setattr(cf, table, {})
            self.addCleanup(setattr, cf, table, old)

    def write(self, name, text):
        p = self.root / name
        p.parent.mkdir(parents=True, exist_ok=True)
        p.write_text(text)

    def doc(self, extra="", flags=FLAGS):
        rows = "".join(f"| `M4DX_{f}` | 0, 1 | 0 | x | y | z |\n" for f in flags)
        self.write(cf.DOC, f"| `M4DX_DIRECT=1` | for players |\n\n## All flags\n\n{rows}\n- `M4DX_PATCHED` (0): old\n{extra}")

    def problems(self):
        return cf.check(self.root)[0]

    def test_match(self):
        self.assertEqual(cf.check(self.root), ([], len(FLAGS) + 1))

    def test_missing_row(self):
        self.doc(flags=FLAGS[1:])  # the player table's mention isn't enough
        self.assertEqual(len(self.problems()), 1)
        self.assertIn("M4DX_DIRECT is read at src/a.rs:5", self.problems()[0])

    def test_no_longer_read(self):
        for extra in ("| `M4DX_GONE` | 0 |\n", "See `M4DX_GONE`.\n"):
            self.doc(extra)
            self.assertEqual(self.problems(), [f"M4DX_GONE is in {cf.DOC}, but nothing in src reads it"])

    def test_two_rows(self):
        self.doc("| `M4DX_STAR` | 0 |\n")
        self.assertEqual(self.problems(), [f"M4DX_STAR has more than one row in {cf.DOC}"])

    def test_built_at_run_time(self):
        for code in ('getenv("M4DX_" #x);', 'var(format!("M4DX_FX_{}", k));', 'var(format!("M4DX_{k}_LOG"));'):
            self.write("src/c.cpp", code)
            self.assertEqual(len(self.problems()), 1, code)
            self.assertIn("builds a flag name at run time", self.problems()[0])
        self.write("src/c.cpp", 'getenv("M4DX_" #x);')
        cf.BUILT = {("src/c.cpp", "M4DX_"): "test"}
        self.assertEqual(self.problems(), [])

    def test_stale_exceptions(self):
        cf.NOT_FLAGS, cf.BUILT = {"M4DX_OLD": "test"}, {("src/a.rs", "M4DX_"): "test"}
        self.assertEqual(len(self.problems()), 2)


if __name__ == "__main__":
    unittest.main()
