import copy
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import tarfile
import unittest
from unittest.mock import patch
from types import SimpleNamespace

from run import check, measure
from report import summarize

class EvidenceChecks(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.temp = tempfile.TemporaryDirectory()
        archive = Path(__file__).resolve().parents[2] / "reports/mex-2026-12-12/evidence.tar.gz"
        with tarfile.open(archive) as source:
            source.extractall(cls.temp.name, filter="data")
        cls.root = Path(cls.temp.name) / "evidence/load"

    @classmethod
    def tearDownClass(cls):
        cls.temp.cleanup()

    def setUp(self):
        self.saved = json.loads((self.root / "runs.jsonl").read_text().splitlines()[0])
        self.path = self.root / self.saved["run"]
        self.report = json.loads((self.path / "report.json").read_text())
        self.adapter = json.loads((self.path / "adapter.json").read_text())

    def test_missing_ack_rejected_even_when_python_is_optimized(self):
        self.report["funnel"]["acked"] -= 1
        with tempfile.TemporaryDirectory() as directory:
            data = Path(directory) / "input.json"
            data.write_text(json.dumps([self.report, self.adapter, self.saved["expected"]]))
            script = "import json,sys; from run import check; check(*json.load(open(sys.argv[1])))"
            result = subprocess.run([sys.executable, "-O", "-c", script, str(data)], capture_output=True)
            self.assertNotEqual(result.returncode, 0)

    def test_missing_samples_rejected(self):
        self.report["ack_service"]["count"] = self.report["ack_corrected"]["count"] = 1
        with self.assertRaises(ValueError): check(self.report, self.adapter, self.saved["expected"])

    def test_tampered_totals_rejected(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory); folder = root / self.saved["run"]; folder.mkdir()
            (folder / "report.json").write_text(json.dumps(self.report))
            (folder / "adapter.json").write_text(json.dumps(self.adapter))
            altered = copy.deepcopy(self.saved); altered["sent"] = 1
            (root / "runs.jsonl").write_text(json.dumps(altered) + "\n")
            with self.assertRaises(ValueError): summarize(root)
            altered = copy.deepcopy(self.saved); altered["target"] = 100
            (root / "runs.jsonl").write_text(json.dumps(altered) + "\n")
            with self.assertRaises(ValueError): summarize(root)

    def test_missing_report_and_timeout_remain_failed_attempts(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory); options = SimpleNamespace(out=root)
            for index, error in enumerate([TimeoutError("timeout"), RuntimeError("startup failed")], 1):
                with patch("run.measure_inner", side_effect=error):
                    result = measure(options, 100, index, 2)
                self.assertFalse(result["valid"])
            (root / "runs.jsonl").write_text(json.dumps(result) + "\n")
            self.assertEqual(summarize(root)[0]["failures"], 1)

    def test_duplicate_runs_are_rejected(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            entry = dict(run="failed-1", target=100, valid=False)
            (root / "runs.jsonl").write_text((json.dumps(entry) + "\n") * 2)
            with self.assertRaises(ValueError): summarize(root)

    def test_script_injection_in_numeric_field_is_rejected(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory); folder = root / self.saved["run"]; folder.mkdir()
            self.saved["service_p99_us"] = "</script><script>alert(1)</script>"
            (folder / "report.json").write_text(json.dumps(self.report))
            (folder / "adapter.json").write_text(json.dumps(self.adapter))
            (root / "runs.jsonl").write_text(json.dumps(self.saved) + "\n")
            with self.assertRaises(ValueError): summarize(root)

if __name__ == "__main__": unittest.main()
