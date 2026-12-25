"""Tests for the Nivra Local PC ML Alpha Studio.

The split, purged-CV and Luau-compilation tests use only the standard library
so they run even before `.venv-ml` is bootstrapped.  Model/factor tests skip
when numpy/pandas/sklearn are unavailable.
"""
from __future__ import annotations

import json
import math
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[1]
if str(REPO_ROOT) not in sys.path:
    sys.path.insert(0, str(REPO_ROOT))

from ml.data import InstrumentSplit  # noqa: E402
from ml.export_luau import compile_luau, write_strategy  # noqa: E402
from ml.meta_label import PurgedKFold  # noqa: E402


class InstrumentSplitTest(unittest.TestCase):
    def test_matches_rust_sha256_vectors(self):
        split = InstrumentSplit()
        # Hardcoded from Nivra's SHA-256 fold `(r*256 + b) % 10`, salt "nivra".
        expected = {
            "0": (8, False),
            "1": (1, True),
            "2": (9, False),
            "NSE_EQ|INE002A01018": (4, True),
            "NSE_EQ|INE009A01021": (7, False),
            "NSE_EQ|INE467B01029": (2, True),
            "NSE_EQ|INE040A01034": (8, False),
            "NSE_EQ|INE001A01036": (6, True),
        }
        for key, (bucket, explore) in expected.items():
            self.assertEqual(split.bucket(key), bucket, key)
            self.assertEqual(split.is_explore(key), explore, key)
            self.assertTrue(split.admits("explore", key) == explore)
            self.assertTrue(split.admits("validate", key) == (not explore))

    def test_70_30_split_ratio_and_custom_salt(self):
        split = InstrumentSplit()
        explore = sum(1 for i in range(10_000) if split.is_explore(str(i)))
        self.assertGreater(explore, 6800)
        self.assertLess(explore, 7200)
        custom = InstrumentSplit(salt="other", explore_mod=5)
        self.assertTrue(1 <= custom.explore_mod < 10)
        with self.assertRaises(ValueError):
            InstrumentSplit(explore_mod=10)


class PurgedKFoldTest(unittest.TestCase):
    def test_purges_overlapping_labels_and_embargo(self):
        horizon = 5
        embargo = 2
        times = list(range(60))
        ends = [t + horizon for t in times]
        cv = PurgedKFold(n_splits=5, embargo=embargo)
        seen_test = []
        for train, test in cv.split_times(times, ends):
            seen_test.extend(test)
            self.assertTrue(train and test)
            test_start = min(times[i] for i in test)
            test_end = max(ends[i] for i in test)
            for i in train:
                self.assertNotIn(i, test)
                # No train label window overlaps the test span.
                self.assertFalse(
                    times[i] <= test_end and ends[i] >= test_start,
                    f"label leak train={i} [{times[i]},{ends[i]}] test=[{test_start},{test_end}]",
                )
                # Embargo window after test span is empty.
                self.assertFalse(
                    test_end < times[i] <= test_end + embargo,
                    f"embargo leak train={i} time={times[i]} test_end={test_end}",
                )
        self.assertEqual(sorted(seen_test), list(range(60)))

    def test_same_timestamp_samples_stay_together(self):
        times = [1, 1, 1, 2, 2, 2, 3, 3, 3, 4, 4, 4]
        ends = [t + 1 for t in times]
        cv = PurgedKFold(n_splits=2, embargo=1)
        folds = list(cv.split_times(times, ends))
        self.assertTrue(folds)
        for _, test in folds:
            test_times = {times[i] for i in test}
            for t in test_times:
                self.assertEqual(
                    sum(1 for i in test if times[i] == t),
                    times.count(t),
                    "all samples at one event time belong to the same fold",
                )


def _synthetic_artifact() -> dict:
    return {
        "features": [
            "residual_momentum",
            "vol_managed_momentum",
            "high_52w_proximity",
            "pullback_uptrend",
            "above_vwap_bps",
            "move_bps",
        ],
        "means": [0.01, 0.2, -0.05, 0.0, 10.0, 5.0],
        "stds": [0.1, 0.3, 0.2, 0.05, 25.0, 20.0],
        "weights": [0.4, 0.2, 0.1, -0.1, 0.3, 0.2],
        "intercept": -0.1,
        "raw_weights": [4.0, 0.67, 0.5, -2.0, 0.012, 0.01],
        "raw_intercept": -0.4,
        "threshold": 0.58,
        "fill_values": {
            "residual_momentum": 0.0,
            "vol_managed_momentum": 0.0,
            "high_52w_proximity": 0.0,
            "pullback_uptrend": 0.0,
            "above_vwap_bps": 0.0,
            "move_bps": 0.0,
        },
    }


class ExportLuauTest(unittest.TestCase):
    def test_compile_all_sleeves_parsimonious_and_contract_clean(self):
        artifact = _synthetic_artifact()
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            for sleeve in ("swing", "options", "intraday"):
                source, params_file = compile_luau(sleeve, artifact)
                self.assertIn("MODEL = {", source)
                self.assertIn("rawget", source)
                self.assertIn("safe_field", source)
                self.assertLessEqual(len(params_file["params"]), 12)
                if sleeve == "swing":
                    self.assertIn("function on_bars(", source)
                    self.assertIn('safe_field(bars, "market")', source)
                    self.assertEqual(params_file["abi"], "archive_bars_luau_v1")
                else:
                    self.assertIn("function on_observation(", source)
                    self.assertIn("conviction = conviction", source)
                    self.assertIn("nivra.adjust_tick_paise", source)
                    self.assertIn("nivra.round_tick_paise", source)
                if sleeve == "options":
                    self.assertEqual(params_file["sleeve"], "options")
                    self.assertIn("obs.options", source)
                info = write_strategy(
                    sleeve,
                    artifact,
                    tmp_path,
                    name=f"test_{sleeve}",
                    params={"min_probability": 0.55},
                )
                self.assertTrue(Path(info["luau_path"]).is_file())
                self.assertTrue(Path(info["params_path"]).is_file())
                json.loads(Path(info["params_path"]).read_text(encoding="utf-8"))
                self.assertLessEqual(info["param_count"], 12)
                # Run the real sandbox check when a nivra binary is available.
                binary = os.environ.get("NIVRA_BIN") or str(
                    REPO_ROOT / "target" / "debug" / "nivra"
                )
                if Path(binary).is_file():
                    proc = subprocess.run(
                        [
                            binary,
                            "strategy-check",
                            "--source",
                            info["luau_path"],
                            "--params",
                            info["params_path"],
                            "--kind",
                            info["kind"],
                        ],
                        capture_output=True,
                        text=True,
                        timeout=120,
                    )
                    self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
                    report = json.loads(proc.stdout)
                    self.assertEqual(report.get("status"), "ok", report)

    def test_params_above_twelve_rejected(self):
        artifact = _synthetic_artifact()
        too_many = {f"p{i}": i for i in range(13)}
        with self.assertRaises(ValueError):
            compile_luau("intraday", artifact, params=too_many)

    def test_non_finite_constants_rejected(self):
        artifact = _synthetic_artifact()
        artifact["intercept"] = float("nan")
        with self.assertRaises(ValueError):
            compile_luau("swing", artifact)


class OptionalDependencyTest(unittest.TestCase):
    def test_triple_barrier_and_purged_meta_label(self):
        try:
            import numpy as np
            import pandas as pd
            from ml.meta_label import fit_meta_labeler, triple_barrier_labels
        except Exception as exc:  # pragma: no cover - environment without deps
            self.skipTest(f"scientific dependencies unavailable: {exc}")
        idx = pd.date_range("2025-01-01", periods=120, freq="D")
        rng = np.random.default_rng(7)
        steps = rng.normal(0.0005, 0.012, size=120)
        close = pd.Series(100.0 * np.cumprod(1.0 + steps), index=idx)
        high = close * 1.004
        low = close * 0.996
        labels = triple_barrier_labels(
            close,
            events=list(idx[::5]),
            highs=high,
            lows=low,
            max_hold=10,
            vol_window=20,
            vertical_label="sign",
        )
        self.assertFalse(labels.empty)
        self.assertTrue(set(labels["label"]).issubset({-1, 0, 1}))
        self.assertTrue((labels["label_end_time"] >= labels.index.to_series()).all())

        # Synthetic meta-label events with clear feature edge.
        rows = []
        for i, day in enumerate(pd.date_range("2024-01-01", periods=300, freq="D")):
            x1 = rng.normal()
            x2 = rng.normal()
            signal = x1 + 0.5 * x2
            win = 1 if rng.random() < 0.55 + 0.15 * math.tanh(signal) else 0
            rows.append(
                {
                    "event_time": i,
                    "label_end_time": i + 3,
                    "primary_signal": 1.0,
                    "forward_return": 0.01 if win else -0.008,
                    "label_binary": win,
                    "x1": x1,
                    "x2": x2,
                    "noise": rng.normal(),
                }
            )
        data = pd.DataFrame(rows)
        result = fit_meta_labeler(
            data,
            ["x1", "x2", "noise"],
            sleeve="swing",
            n_splits=5,
            embargo=2,
            max_features=2,
            include_lightgbm=False,
            periods_per_year=252.0,
        )
        self.assertLessEqual(len(result.artifact["features"]), 2)
        self.assertIn("oof_metrics", result.artifact)
        self.assertTrue(math.isfinite(result.artifact["threshold"]))
        self.assertIn("precision", result.metrics)
        self.assertIn("trades_per_year", result.metrics)
        self.assertIn("max_zero_trade_drought_periods", result.metrics)


if __name__ == "__main__":
    unittest.main(verbosity=2)
