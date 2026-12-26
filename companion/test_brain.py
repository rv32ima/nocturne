#!/usr/bin/env python3
"""Unit tests for Nocturne's Phase 4 self-refining Bayesian bedtime & thermal learner."""

import datetime
import math
import tempfile
import unittest
from pathlib import Path

import numpy as np

from nocturne_brain import (
    BayesianThermalLearner,
    BedtimePredictor,
    SideBrain,
    build_features,
)
from train_stager import FEATURE_KEYS, compute_epoch_features, train_tcn


class TestNocturneBrain(unittest.TestCase):
    def test_zero_prior_on_night_one_is_safe(self):
        learner = BayesianThermalLearner()
        x = build_features("deep", ambient_f=72.0, humidity_pct=45.0, elapsed_hours=2.0, local_hour=1.5)
        offset, mean, std, conf = learner.predict(x)
        self.assertEqual(offset, 0.0)
        self.assertAlmostEqual(mean, 0.0)
        self.assertGreater(std, 0.4)
        self.assertLess(conf, 0.6)

    def test_learns_deep_sleep_cool_bias_from_repeated_taps_without_corrupting_rem(self):
        learner = BayesianThermalLearner()
        x_deep = build_features("deep", ambient_f=74.0, humidity_pct=45.0, elapsed_hours=2.0, local_hour=1.5)
        x_rem = build_features("rem", ambient_f=74.0, humidity_pct=45.0, elapsed_hours=6.0, local_hour=5.5)

        # Simulate 8 nights of double-tapping -2 F during Deep sleep, neutral during REM
        for _ in range(8):
            learner.update(x_deep, target_offset_f=-2.0, weight=2.0, explicit=True)
            learner.update(x_rem, target_offset_f=0.0, weight=1.5, explicit=True)
            learner.decay_night()

        off_deep, _, _, conf_deep = learner.predict(x_deep)
        off_rem, _, _, _ = learner.predict(x_rem)
        self.assertLessEqual(off_deep, -1.0)
        self.assertGreaterEqual(off_rem, -0.5)
        self.assertLessEqual(off_rem, 0.5)
        self.assertGreater(conf_deep, 0.5)

    def test_seasonal_decay_returns_toward_zero(self):
        learner = BayesianThermalLearner()
        x = build_features("deep", ambient_f=70.0, humidity_pct=45.0, elapsed_hours=2.0, local_hour=1.0)
        for _ in range(6):
            learner.update(x, -2.5, weight=2.0, explicit=True)
        off_before, _, _, _ = learner.predict(x)
        self.assertLessEqual(off_before, -1.5)

        for _ in range(90):
            learner.decay_night(gamma=0.95)
        off_after, _, _, _ = learner.predict(x)
        self.assertGreater(off_after, off_before)

    def test_weekday_vs_weekend_bedtime_predictor(self):
        pred = BedtimePredictor(alpha=0.35)
        # Mon-Thu nights around 23:00
        for day in (14, 15, 16, 17):  # Dec 2026 Mon-Thu
            pred.observe(datetime.datetime(2026, 12, day, 23, 0))
        # Fri-Sat nights around 01:00 next morning (still Fri/Sat night!)
        pred.observe(datetime.datetime(2026, 12, 19, 1, 0))  # Fri night -> Sat 01:00
        pred.observe(datetime.datetime(2026, 12, 20, 1, 30))  # Sat night -> Sun 01:30

        wd = pred.predict("weekday")
        we = pred.predict("weekend")
        self.assertEqual(wd["bedtime_hhmm"], "23:00")
        self.assertEqual(wd["recommended_prep_hhmm"], "22:30")
        self.assertIn(we["bedtime_hhmm"], ("01:10", "01:11", "01:12"))

    def test_side_brain_roundtrip_persistence(self):
        with tempfile.TemporaryDirectory() as td:
            p = Path(td) / "model-right.json"
            b1 = SideBrain("right", p)
            now = datetime.datetime(2026, 12, 26, 1, 30)
            b1.on_presence(True, 1000.0, now)
            b1.on_explicit_feedback(-1.5, "deep", 72.0, 45.0, now)
            self.assertTrue(p.exists())

            b2 = SideBrain("right", p)
            self.assertEqual(b2.thermal.n_explicit, 1)
            self.assertIsNotNone(b2.bedtime.predict("weekend"))

    def test_tcn_stager_feature_extraction_and_causal_training(self):
        fs = 50.0
        t = np.arange(int(fs * 30)) / fs
        piezo = 100_000.0 * np.sin(2.0 * math.pi * 0.25 * t) + 12_000.0 * np.sin(
            2.0 * math.pi * 8.0 * t
        ) * np.maximum(0.0, np.sin(2.0 * math.pi * 1.1 * t))
        feats = compute_epoch_features(
            piezo, fs, [[1000, 1000, 1000, 1300, 1320, 1280]], "right", [66.0, 66.5], [15.0, 15.1], 1.5
        )
        self.assertAlmostEqual(feats["breath_peak_hz"], 0.25, delta=0.05)
        self.assertGreater(feats["log_e_breath"], feats["log_e_cardiac"])

        # Synthetic 120-epoch sequence across 4 stages -> causal 1D-TCN learns cleanly on CPU
        rng = np.random.default_rng(7)
        n_ep = 120
        y = np.array(([0] * 10 + [1] * 15 + [2] * 20 + [3] * 15) * 2, dtype=np.int64)
        x = rng.normal(0.0, 0.3, size=(n_ep, len(FEATURE_KEYS))).astype(np.float32)
        for cls in range(4):
            x[y == cls, cls] += 2.5
        model, mean, std, val_acc = train_tcn(x, y, steps=80, lr=5e-3)
        self.assertGreater(val_acc, 0.85)
        self.assertEqual(mean.shape[0], len(FEATURE_KEYS))
        self.assertEqual(std.shape[0], len(FEATURE_KEYS))
        self.assertLess(sum(p.numel() for p in model.parameters()), 60_000)


if __name__ == "__main__":
    unittest.main()
