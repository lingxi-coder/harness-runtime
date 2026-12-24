#!/usr/bin/env python3
"""Exercise the production checker with isolated copies of the current audit store."""
from pathlib import Path
import re
import shutil
import sys
import tempfile
import unittest

REPO = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(REPO / "scripts"))
import verify_reviewed_import as checker
import verify_supplement as supplement


class ReviewedImportTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        shutil.copytree(REPO / checker.FOLDER, self.root / checker.FOLDER)
        for filename in ("config.toml", "imports.lock"):
            shutil.copyfile(REPO / "supply-chain" / filename, self.root / "supply-chain" / filename)
        self.config = self.root / "supply-chain/config.toml"
        self.lock = self.root / "supply-chain/imports.lock"

    def test_supplement_rejects_changed_anchor_and_duplicate_records(self):
        shutil.copytree(REPO / supplement.FOLDER, self.root / supplement.FOLDER)
        supplement.validate(self.root)
        original = self.config.read_text()
        self.config.write_text(original.replace(supplement.COMMIT, "0" * 40))
        with self.assertRaises(ValueError):
            supplement.validate(self.root)
        self.config.write_text(original)
        lock = self.lock.read_text()
        start = lock.index("[[audits." + supplement.ALIAS + ".")
        end = lock.index("\n[[", start + 1)
        self.lock.write_text(lock + "\n" + lock[start:end] + "\n")
        with self.assertRaises(ValueError):
            supplement.validate(self.root)

    def reject(self, path, replacement):
        original = path.read_text()
        self.assertNotEqual(original, replacement)
        path.write_text(replacement)
        try:
            with self.assertRaises(ValueError):
                checker.validate(self.root)
        finally:
            path.write_text(original)

    def test_unmodified_store(self):
        checker.validate(self.root)

    def test_pin_and_criteria_mapping(self):
        text = self.config.read_text()
        self.reject(self.config, text.replace(checker.COMMIT, "main"))
        self.reject(self.config, text + f'\n[imports.{checker.ALIAS}.criteria-map]\nsafe-to-run = "safe-to-deploy"\n')

    def test_snapshot_and_provenance_digests(self):
        for name in ("audits.toml", "provenance.json"):
            path = self.root / checker.FOLDER / name
            self.reject(path, path.read_text() + "\n")

    def test_missing_duplicate_and_forged_records(self):
        text = self.lock.read_text()
        match = re.search(r"^\[\[audits\." + re.escape(checker.ALIAS) + r"\.audits\.[^\n]+\n.*?(?=^\[|\Z)",
                          text, flags=re.MULTILINE | re.DOTALL)
        self.assertIsNotNone(match)
        row = match.group()
        for change in ("", row * 2, row.replace('who = "', 'who = "Forged '),
                       row.replace('safe-to-deploy', 'safe-to-run')):
            self.reject(self.lock, text.replace(row, change, 1))

    def test_wildcards_and_trust(self):
        for key in ("wildcard-audits", "trusted"):
            self.reject(self.lock, self.lock.read_text() + f"\n[[audits.{checker.ALIAS}.{key}.example]]\nuser-id = 1\n")


if __name__ == "__main__":
    unittest.main()
