#!/usr/bin/env python3
"""Unit tests for Nocturne's Phase 4 self-refining Bayesian bedtime & thermal learner."""

import datetime
import gzip
import json
import math
import tempfile
import unittest
from pathlib import Path

import numpy as np

from nocturne_brain import (
    BayesianThermalLearner,
    BedtimePredictor,
    GoogleHealthSync,
    SideBrain,
    StagerManager,
    _parse_side_action_path,
    build_brain_status_payload,
    build_features,
    evaluate_promotion_gate,
    merge_sleep_labels,
    resolve_token_path,
)
from train_stager import (
    FEATURE_KEYS,
    EpochAccumulator,
    NumpyCausalTCN,
    compute_epoch_features,
    export_model_npz,
    inventory_paired_nights,
    run_loocv_and_train,
    train_tcn,
)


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
        self.assertLess(sum(p.numel() for p in model.parameters()), 40_000)

        # Verify pure-NumPy .npz export matches PyTorch logits 1:1
        import torch

        with tempfile.TemporaryDirectory() as td:
            npz = Path(td) / "stager.npz"
            export_model_npz(model, mean, std, npz)
            np_tcn = NumpyCausalTCN.load(npz)
            np_logits = np_tcn.forward_logits(x[:64])
            with torch.inference_mode():
                xt = torch.from_numpy(((x[:64] - mean) / std).astype(np.float32).T).unsqueeze(0)
                pt_logits = model(xt).squeeze(0).cpu().numpy()
            self.assertLess(float(np.max(np.abs(np_logits - pt_logits))), 1e-4)

    def test_cumulative_label_merge_preserves_older_nights(self):
        night1 = [
            {"start_ms": 1_700_000_000_000, "end_ms": 1_700_000_600_000, "stage": "light"},
            {"start_ms": 1_700_000_600_000, "end_ms": 1_700_001_200_000, "stage": "deep"},
        ]
        night2_overlap = [
            {"start_ms": 1_700_000_600_000, "end_ms": 1_700_001_200_000, "stage": "DEEP"},
            {"start_ms": 1_700_086_400_000, "end_ms": 1_700_087_000_000, "stage": "rem"},
        ]
        merged = merge_sleep_labels(night1, night2_overlap)
        self.assertEqual(len(merged), 3)
        self.assertEqual([m["stage"] for m in merged], ["light", "deep", "rem"])

    def test_dual_stream_accumulator_inventory_and_loocv_promotion_gate(self):
        # Verify EpochAccumulator distinguishes dual-stream 0x34+0x35 from legacy 0x35-only
        acc = EpochAccumulator(side="right", epoch_secs=30)
        base_ms = 1_798_300_000_000
        t_p = np.arange(1500) / 100.0
        t_l = np.arange(750) / 50.0
        p_vals = (5000.0 * np.sin(2.0 * math.pi * 8.0 * t_p)).astype(int).tolist()
        l_vals = (80000.0 * np.sin(2.0 * math.pi * 0.25 * t_l)).astype(int).tolist()
        acc.feed({"t": "piezo", "ts": base_ms + 1000, "hz": 100, "l": [0] * 1500, "r": p_vals})
        acc.feed({"t": "lps", "ts": base_ms + 1000, "hz": 50, "l": [0] * 750, "r": l_vals})
        acc.feed(
            {
                "t": "cap",
                "ts": base_ms + 2000,
                "z": [1000, 1000, 1000, 1400, 1450, 1420],
                "lp": False,
                "rp": True,
                "rhr": 62.0,
                "rhrv": 85.0,
                "rbr": 15.0,
                "rbr_r": 0.62,
                "rrest": 8.0,
                "rstage": "deep",
            }
        )
        ep = acc.finish()
        self.assertIsNotNone(ep)
        self.assertEqual(ep["has_piezo34"], 1.0)
        self.assertEqual(ep["pod_stage"], "deep")
        self.assertAlmostEqual(ep["pod_br_r_mean"], 0.62, delta=0.01)

        # Verify multi-night LOO-CV + pure-NumPy export + promotion gate
        rng = np.random.default_rng(11)
        ready_nights = []
        for ni in range(3):
            y = np.array(([0] * 8 + [1] * 12 + [2] * 12 + [3] * 8), dtype=np.int64)
            eps = []
            for idx, cls in enumerate(y.tolist()):
                row = {k: float(rng.normal(0.0, 0.25)) for k in FEATURE_KEYS}
                row[FEATURE_KEYS[cls]] += 3.0
                row["has_piezo34"] = 1.0
                row["epoch_ts_ms"] = base_ms + ni * 86_400_000 + idx * 30_000
                eps.append(row)
            ready_nights.append(
                {
                    "date": f"2026-12-{25 + ni:02d}",
                    "epochs": eps,
                    "y": y,
                    "pod_y": [1] * len(y),  # weak all-light heuristic baseline
                }
            )

        with tempfile.TemporaryDirectory() as td:
            out_npz = Path(td) / "cand.npz"
            rep = run_loocv_and_train(ready_nights, out_npz, steps=60, lr=5e-3)
            self.assertEqual(rep["cv_mode"], "leave_one_night_out")
            self.assertEqual(rep["nights_used"], 3)
            self.assertGreater(rep["cv_metrics"]["macro_f1"], 0.85)
            self.assertLess(rep["export_max_diff"], 1e-3)

            # Gated at 7 nights -> rejected until enrollment complete
            ok_7, reason_7 = evaluate_promotion_gate(rep, None, target_nights=7)
            self.assertFalse(ok_7)
            self.assertIn("3/7", reason_7)

            # Once enrollment target (3) reached and beats heuristic -> promoted!
            ok_3, _ = evaluate_promotion_gate(rep, None, target_nights=3)
            self.assertTrue(ok_3)

            # Active model with identical macro-F1 -> rejected (+0.005 margin required)
            ok_same, _ = evaluate_promotion_gate(rep, rep, target_nights=3)
            self.assertFalse(ok_same)

            # StagerManager rollback & toggle persistence
            mgr = StagerManager(Path(td), raw_dir=None, side="right", target_nights=3)
            mgr.active_model = {"path": str(out_npz), "nights_used": 3, "cv_metrics": rep["cv_metrics"]}
            mgr.previous_model = {"path": str(out_npz), "nights_used": 2, "cv_metrics": rep["cv_metrics"]}
            mgr._save_state_atomic()
            mgr._reload_active_model()
            self.assertTrue(mgr.status_dict()["model_loaded"])
            self.assertFalse(mgr.toggle_enabled())
            self.assertFalse(mgr.status_dict()["model_loaded"])
            self.assertTrue(mgr.rollback())
            self.assertEqual(mgr.active_model["nights_used"], 2)

            # Verify archive inventory classifies ready vs legacy_0x35 cleanly
            raw_dir = Path(td) / "raw"
            raw_dir.mkdir()
            arch = raw_dir / "nocturne-2026-12-27.jsonl.gz"
            with gzip.open(arch, "wt", encoding="utf-8") as fh:
                for b in range(65):
                    ts = base_ms + b * 30_000
                    fh.write(json.dumps({"t": "piezo", "ts": ts + 500, "hz": 100, "l": [0] * 1100, "r": p_vals[:1100]}) + "\n")
                    fh.write(json.dumps({"t": "lps", "ts": ts + 500, "hz": 50, "l": [0] * 600, "r": l_vals[:600]}) + "\n")
                    fh.write(json.dumps({"t": "cap", "ts": ts + 1000, "z": [1000, 1000, 1000, 1400, 1420, 1410], "lp": False, "rp": True}) + "\n")
            lbls = Path(td) / "health-labels-right.json"
            lbls.write_text(
                json.dumps(
                    [
                        {"start_ms": base_ms, "end_ms": base_ms + 32 * 30_000, "stage": "light"},
                        {"start_ms": base_ms + 32 * 30_000, "end_ms": base_ms + 70 * 30_000, "stage": "deep"},
                    ]
                ),
                encoding="utf-8",
            )
            inv = inventory_paired_nights(
                raw_dir, lbls, "right", cache_dir=Path(td) / "cache", target_nights=7, min_labeled_epochs=60
            )
            self.assertEqual(inv["ready_count"], 1)
            self.assertEqual(inv["nights"][0]["status"], "ready")

    def test_per_side_token_resolution_and_action_routing(self):
        with tempfile.TemporaryDirectory() as td:
            d = Path(td)
            legacy = d / "google_health_token.json"
            legacy.write_text('{"access_token":"tok"}', encoding="utf-8")
            # Right side seamlessly reuses existing legacy token; left side gets its own independent file
            self.assertEqual(resolve_token_path(d, "right"), legacy)
            self.assertEqual(resolve_token_path(d, "left"), d / "google_health_token-left.json")

            self.assertEqual(_parse_side_action_path("/api/side/left/stager/scan", {}, "right"), ("left", "/stager/scan"))
            self.assertEqual(_parse_side_action_path("/api/side/right/health/sync", {}, "right"), ("right", "/health/sync"))
            self.assertEqual(_parse_side_action_path("/stager/train", {"side": ["left"]}, "right"), ("left", "/stager/train"))
            self.assertEqual(_parse_side_action_path("/stager/train", {}, "right"), ("right", "/stager/train"))

            brains = {s: SideBrain(s, d / f"model-{s}.json") for s in ("left", "right")}
            hs = {s: GoogleHealthSync(d, resolve_token_path(d, s), side=s) for s in ("left", "right")}
            stg = {s: StagerManager(d, raw_dir=None, side=s) for s in ("left", "right")}
            payload = build_brain_status_payload("https://brain.example", brains, hs, stg, default_side="right")
            self.assertEqual(payload["sides"]["left"]["health"]["side"], "left")
            self.assertEqual(payload["sides"]["right"]["health"]["side"], "right")
            self.assertEqual(payload["sides"]["left"]["stager"]["side"], "left")
            self.assertEqual(payload["sides"]["right"]["stager"]["side"], "right")
            self.assertFalse(payload["sides"]["left"]["health"]["has_token"])
            self.assertTrue(payload["sides"]["right"]["health"]["has_token"])


if __name__ == "__main__":
    unittest.main()
