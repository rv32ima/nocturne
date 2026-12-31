#!/usr/bin/env python3
"""Unit tests for Nocturne's Phase 4 self-refining Bayesian bedtime & thermal learner."""

import datetime
import gzip
import json
import math
import os
import tempfile
import unittest
from pathlib import Path

import numpy as np

from nocturne_brain import (
    BayesianThermalLearner,
    BedtimePredictor,
    BrainRuntimeMetrics,
    GoogleHealthSync,
    SideBrain,
    StagerManager,
    _parse_side_action_path,
    build_brain_status_payload,
    build_features,
    evaluate_promotion_gate,
    merge_sleep_labels,
    render_prometheus_metrics,
    resolve_token_path,
)
from train_stager import (
    BR_GATED_KEYS,
    DEFAULT_DILATIONS,
    FEATURE_KEYS,
    HR_GATED_KEYS,
    IGNORE_INDEX,
    EpochAccumulator,
    NumpyCausalTCN,
    _standardize_matrix,
    compute_epoch_features,
    compute_feature_stats,
    compute_transition_metrics,
    decode_smoothed_stages,
    expand_night_grid,
    export_model_npz,
    inventory_paired_nights,
    run_loocv_and_train,
    smooth_causal_logits,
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
        x[:, FEATURE_KEYS.index("occupied_epoch")] = 1.0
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
            self.assertEqual(np_tcn.norm_type, "channel_layernorm")
            self.assertEqual(tuple(np_tcn.dilations), DEFAULT_DILATIONS)
            np_logits = np_tcn.forward_logits(x[:64])
            with torch.inference_mode():
                xt = torch.from_numpy(_standardize_matrix(x[:64], mean, std, FEATURE_KEYS).T).unsqueeze(0)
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
                row["occupied_epoch"] = 1.0
                row["elapsed_hours"] = round(1.0 + idx * 30.0 / 3600.0, 3)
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

    def test_strict_causality_and_sequence_length_invariance(self):
        import torch

        rng = np.random.default_rng(19)
        x = rng.normal(0.0, 1.0, size=(160, len(FEATURE_KEYS))).astype(np.float32)
        x[:, FEATURE_KEYS.index("occupied_epoch")] = 1.0
        x[:, FEATURE_KEYS.index("has_hr")] = 1.0
        x[:, FEATURE_KEYS.index("has_br")] = 1.0
        x[:, FEATURE_KEYS.index("pod_hrv_mean")] = np.abs(x[:, FEATURE_KEYS.index("pod_hrv_mean")]) + 40.0
        y = (np.arange(160) // 40).astype(np.int64)

        model, mean, std, _ = train_tcn(x, y, steps=8, lr=3e-3)
        model.eval()
        self.assertEqual(DEFAULT_DILATIONS, (1, 2, 4, 8, 16))
        rf_epochs = 1 + 2 * (3 - 1) * sum(DEFAULT_DILATIONS)
        self.assertEqual(rf_epochs, 125)

        x_perturbed = x.copy()
        with tempfile.TemporaryDirectory() as td:
            npz = Path(td) / "causal.npz"
            export_model_npz(model, mean, std, npz)
            np_tcn = NumpyCausalTCN.load(npz)
            full_np = np_tcn.forward_logits(x)

            with torch.inference_mode():
                full_pt = (
                    model(torch.from_numpy(_standardize_matrix(x, mean, std, FEATURE_KEYS).T).unsqueeze(0))
                    .squeeze(0)
                    .cpu()
                    .numpy()
                )

                for t in (1, 5, 32, 95, 128):
                    # 1) Truncated prefix matches full-sequence output at index t - 1
                    pref_np = np_tcn.forward_logits(x[:t])[:, -1]
                    pref_pt = (
                        model(
                            torch.from_numpy(_standardize_matrix(x[:t], mean, std, FEATURE_KEYS).T).unsqueeze(0)
                        )
                        .squeeze(0)[:, -1]
                        .cpu()
                        .numpy()
                    )
                    self.assertLess(float(np.max(np.abs(pref_np - full_np[:, t - 1]))), 1e-5)
                    self.assertLess(float(np.max(np.abs(pref_pt - full_pt[:, t - 1]))), 1e-5)
                    self.assertLess(float(np.max(np.abs(pref_np - pref_pt))), 1e-4)

                    # 2) Massively perturbing future epochs t..T leaves index t - 1 unchanged
                    x_mod = x_perturbed.copy()
                    x_mod[t:] += 50.0
                    mod_np = np_tcn.forward_logits(x_mod)[:, t - 1]
                    mod_pt = (
                        model(
                            torch.from_numpy(_standardize_matrix(x_mod, mean, std, FEATURE_KEYS).T).unsqueeze(0)
                        )
                        .squeeze(0)[:, t - 1]
                        .cpu()
                        .numpy()
                    )
                    self.assertLess(float(np.max(np.abs(mod_np - full_np[:, t - 1]))), 1e-5)
                    self.assertLess(float(np.max(np.abs(mod_pt - full_pt[:, t - 1]))), 1e-5)

    def test_missing_vitals_zero_sigma_cap_baseline_and_fresh_keys(self):
        # Verify missing-vital rows standardize to exact 0.0 instead of a -7.5 sigma spike.
        n = 20
        x = np.zeros((n, len(FEATURE_KEYS)), dtype=np.float32)
        x[:, FEATURE_KEYS.index("occupied_epoch")] = 1.0
        x[:, FEATURE_KEYS.index("has_hr")] = 1.0
        x[:, FEATURE_KEYS.index("has_br")] = 1.0
        x[:, FEATURE_KEYS.index("pod_hr_mean")] = np.linspace(55.0, 65.0, n)
        x[:, FEATURE_KEYS.index("pod_hr_std")] = np.linspace(0.5, 2.0, n)
        x[:, FEATURE_KEYS.index("pod_hrv_mean")] = np.linspace(50.0, 90.0, n)
        x[:, FEATURE_KEYS.index("pod_br_mean")] = np.linspace(12.0, 16.0, n)
        x[:, FEATURE_KEYS.index("pod_br_std")] = np.linspace(0.2, 0.8, n)
        x[:, FEATURE_KEYS.index("pod_br_r_mean")] = np.linspace(0.4, 0.8, n)
        # Drop both HR and BR on row 10 (raw values stay 0.0)
        for k in ("has_hr", "has_br") + HR_GATED_KEYS + BR_GATED_KEYS:
            x[10, FEATURE_KEYS.index(k)] = 0.0

        mean, std = compute_feature_stats(x, None, FEATURE_KEYS)
        # Mean must exclude row 10's zeros
        self.assertAlmostEqual(float(mean[FEATURE_KEYS.index("pod_hr_mean")]), 60.0, delta=0.5)
        self.assertAlmostEqual(float(mean[FEATURE_KEYS.index("pod_br_mean")]), 14.0, delta=0.2)

        z = _standardize_matrix(x, mean, std, FEATURE_KEYS)
        for k in HR_GATED_KEYS + BR_GATED_KEYS:
            self.assertAlmostEqual(float(z[10, FEATURE_KEYS.index(k)]), 0.0, places=5)
        self.assertEqual(float(x[10, FEATURE_KEYS.index("has_hr")]), 0.0)
        self.assertEqual(float(x[10, FEATURE_KEYS.index("has_br")]), 0.0)

        # Verify hello cap_baseline subtraction and fresh-vital key precedence over held values.
        base_ms = 1_798_300_000_000
        t_p = np.arange(1500) / 100.0
        t_l = np.arange(750) / 50.0
        p_vals = (5000.0 * np.sin(2.0 * math.pi * 8.0 * t_p)).astype(int).tolist()
        l_vals = (80000.0 * np.sin(2.0 * math.pi * 0.25 * t_l)).astype(int).tolist()

        acc_new = EpochAccumulator(side="right", epoch_secs=30)
        acc_new.feed({"t": "hello", "ts": base_ms, "cap_baseline": {"zones": [1000, 1000, 1000, 1100, 1100, 1100]}})
        acc_new.feed({"t": "piezo", "ts": base_ms + 500, "hz": 100, "l": [0] * 1500, "r": p_vals})
        acc_new.feed({"t": "lps", "ts": base_ms + 500, "hz": 50, "l": [0] * 750, "r": l_vals})
        # New daemon sends rfhr/rfbr explicitly as null when vitals are held -> must NOT fall back!
        acc_new.feed(
            {
                "t": "cap",
                "ts": base_ms + 1000,
                "z": [1000, 1000, 1000, 1400, 1450, 1420],
                "lp": False,
                "rp": True,
                "rhr": 65.0,
                "rfhr": None,
                "rbr": 15.0,
                "rfbr": None,
            }
        )
        ep_new = acc_new.finish()
        self.assertIsNotNone(ep_new)
        self.assertAlmostEqual(ep_new["cap_side_sum"], 970.0, delta=0.1)
        self.assertEqual(ep_new["has_hr"], 0.0)
        self.assertEqual(ep_new["has_br"], 0.0)
        self.assertIn("log_breath_peak_prom", ep_new)
        self.assertIn("partner_motion_log_ratio", ep_new)
        self.assertIn("cardiac_breath_log_ratio", ep_new)

        # Legacy archive omitting rfhr/rfbr falls back to held rhr/rbr cleanly.
        acc_old = EpochAccumulator(side="right", epoch_secs=30)
        acc_old.feed({"t": "piezo", "ts": base_ms + 500, "hz": 100, "l": [0] * 1500, "r": p_vals})
        acc_old.feed({"t": "lps", "ts": base_ms + 500, "hz": 50, "l": [0] * 750, "r": l_vals})
        acc_old.feed(
            {
                "t": "cap",
                "ts": base_ms + 1000,
                "z": [1000, 1000, 1000, 1400, 1450, 1420],
                "lp": False,
                "rp": True,
                "rhr": 64.0,
                "rbr": 14.5,
            }
        )
        ep_old = acc_old.finish()
        self.assertEqual(ep_old["has_hr"], 1.0)
        self.assertEqual(ep_old["has_br"], 1.0)
        self.assertAlmostEqual(ep_old["pod_hr_mean"], 64.0, delta=0.01)

    def test_gap_grid_expansion_session_reset_and_circadian_features(self):
        # 1) Unified 2h session boundary in EpochAccumulator (50m gap stays continuous, 2h resets)
        acc = EpochAccumulator(side="right", epoch_secs=30)
        base_ms = 1_798_300_000_000
        t_p = np.arange(1200) / 100.0
        p_vals = (5000.0 * np.sin(2.0 * math.pi * 8.0 * t_p)).astype(int).tolist()

        def feed_bucket(ts_ms: int):
            e1 = acc.feed({"t": "piezo", "ts": ts_ms + 500, "hz": 100, "l": [0] * 1200, "r": p_vals})
            e2 = acc.feed({"t": "cap", "ts": ts_ms + 1000, "z": [1000] * 6, "lp": False, "rp": True})
            return e1 if e1 is not None else e2

        feed_bucket(base_ms)
        ep0 = feed_bucket(base_ms + 50 * 60 * 1000)  # triggers flush of bucket 0
        ep1 = feed_bucket(base_ms + 50 * 60 * 1000 + 2 * 3600 * 1000)  # flushes 50m bucket
        ep2 = acc.finish()  # flushes post-2h bucket
        self.assertAlmostEqual(ep0["elapsed_hours"], 0.0, delta=0.01)
        self.assertAlmostEqual(ep1["elapsed_hours"], 50.0 / 60.0, delta=0.02)
        self.assertAlmostEqual(ep2["elapsed_hours"], 0.0, delta=0.01)

        # Verify circadian phase encoding matches local wall-clock timestamp
        dt = datetime.datetime.fromtimestamp(base_ms / 1000.0).astimezone()
        ang = 2.0 * math.pi * (dt.hour + dt.minute / 60.0 + dt.second / 3600.0) / 24.0
        self.assertAlmostEqual(ep0["circ_sin"], math.sin(ang), delta=0.005)
        self.assertAlmostEqual(ep0["circ_cos"], math.cos(ang), delta=0.005)

        # 2) Mid-session 10m gap expands into 19 synthetic gap steps with y=-100 and 0.0 sensor z-scores
        ep_a = {k: 1.0 for k in FEATURE_KEYS}
        ep_a.update({"epoch_ts_ms": base_ms, "elapsed_hours": 0.0, "occupied_epoch": 1.0})
        ep_b = dict(ep_a)
        ep_b.update({"epoch_ts_ms": base_ms + 10 * 60 * 1000, "elapsed_hours": round(10.0 / 60.0, 3)})
        grid_eps, grid_y, occ_mask, _ = expand_night_grid([ep_a, ep_b], y=[1, 2])
        self.assertEqual(len(grid_eps), 21)
        self.assertEqual(int(np.sum(occ_mask)), 2)
        self.assertEqual(int(np.sum(grid_y == IGNORE_INDEX)), 19)
        self.assertEqual(grid_eps[5]["occupied_epoch"], 0.0)
        self.assertEqual(grid_eps[5]["has_hr"], 0.0)
        self.assertEqual(grid_eps[5]["has_br"], 0.0)
        self.assertAlmostEqual(grid_eps[5]["elapsed_hours"], 2.5 / 60.0, delta=0.01)

        arr = np.asarray([[float(ep.get(k, 0.0)) for k in FEATURE_KEYS] for ep in grid_eps], dtype=np.float32)
        mean, std = compute_feature_stats(arr, grid_y, FEATURE_KEYS)
        z = _standardize_matrix(arr, mean, std, FEATURE_KEYS)
        self.assertAlmostEqual(float(z[5, FEATURE_KEYS.index("log_rms_hp")]), 0.0, places=5)
        self.assertAlmostEqual(float(z[5, FEATURE_KEYS.index("has_hr")]), 0.0, places=5)
        self.assertAlmostEqual(float(z[5, FEATURE_KEYS.index("occupied_epoch")]), -1.0, places=5)

    def test_causal_ema_hysteresis_flap_metrics_and_chatter_gate(self):
        # Alternating borderline logits (A->B->A every 30s) simulate noisy raw flapping.
        raw_logits = np.zeros((4, 40), dtype=np.float32)
        for i in range(40):
            if i < 20:
                # Light with noisy 1-epoch borderline Deep blips
                raw_logits[:, i] = [0.0, 1.0, 1.15 if (i % 2 == 1) else 0.7, 0.0]
            else:
                # Sustained Deep transition
                raw_logits[:, i] = [0.0, 0.4, 2.2, 0.0]
        raw_preds = np.argmax(raw_logits, axis=0)
        smoothed = smooth_causal_logits(raw_logits, alpha=0.45)
        eh = np.linspace(1.0, 1.33, 40, dtype=np.float32)
        smooth_preds = decode_smoothed_stages(smoothed, elapsed_hours=eh)
        raw_m = compute_transition_metrics(raw_preds)
        smooth_m = compute_transition_metrics(smooth_preds)
        self.assertGreater(raw_m["transitions_per_hour"], 25.0)
        self.assertGreater(raw_m["ping_pongs"], 5)
        self.assertLess(smooth_m["transitions_per_hour"], 6.0)
        self.assertEqual(smooth_m["ping_pongs"], 0)

        # Promotion gate rejects chattery model even with great macro-F1 & sleep/wake acc.
        chattery_report = {
            "nights_used": 7,
            "cv_metrics": {
                "macro_f1": 0.78,
                "acc_sleep_wake": 0.92,
                "transitions_per_hour": 16.5,
            },
            "heuristic_metrics": {"coverage": 0.9, "macro_f1": 0.55},
        }
        ok, reason = evaluate_promotion_gate(chattery_report, None, target_nights=7)
        self.assertFalse(ok)
        self.assertIn("chatter ceiling", reason)

        # StagerManager online hysteresis & chatter telemetry with deterministic mock TCN
        class _ScriptedTCN:
            def __init__(self, seq):
                self.seq = list(seq)
                self.idx = 0
                self.feature_keys = list(FEATURE_KEYS)
                self.stages = ["awake", "light", "deep", "rem"]

            def forward_logits(self, x_raw):
                v = np.asarray(self.seq[min(self.idx, len(self.seq) - 1)], dtype=np.float32)
                self.idx += 1
                return np.repeat(v[:, None], x_raw.shape[0], axis=1)

        with tempfile.TemporaryDirectory() as td:
            mgr = StagerManager(Path(td), raw_dir=None, side="right")
            mgr._active_tcn = _ScriptedTCN(
                [
                    [0.0, 2.0, 0.0, 0.0],  # light (commits immediately)
                    [0.0, 0.7, 1.35, 0.0],  # borderline deep blip -> EMA stays light
                    [0.0, 2.0, 0.0, 0.0],  # back to light -> ping-pong suppressed!
                    [0.0, 0.3, 1.9, 0.0],  # deep starts rising in EMA
                    [0.0, 0.2, 2.2, 0.0],  # deep #1 after EMA (prob < 0.65 -> candidate)
                    [0.0, 0.2, 2.2, 0.0],  # deep #2 after EMA -> commits deep!
                ]
            )
            base_ms = 1_798_300_000_000
            t_p = np.arange(1200) / 100.0
            p_vals = (5000.0 * np.sin(2.0 * math.pi * 8.0 * t_p)).astype(int).tolist()

            preds = []
            for bi in range(7):  # flushing bucket bi+1 emits bucket bi
                ts = base_ms + bi * 30_000
                r1 = mgr.feed_raw_event({"t": "piezo", "ts": ts + 500, "hz": 100, "l": [0] * 1200, "r": p_vals})
                if r1 is not None:
                    preds.append(r1)
                r2 = mgr.feed_raw_event({"t": "cap", "ts": ts + 1000, "z": [1000] * 6, "lp": False, "rp": True})
                if r2 is not None:
                    preds.append(r2)
            self.assertEqual(len(preds), 6)
            self.assertEqual(preds[0]["stage"], "light")
            self.assertEqual(preds[1]["stage"], "light")
            self.assertEqual(preds[2]["stage"], "light")
            self.assertEqual(preds[4]["stage"], "light")
            self.assertEqual(preds[5]["stage"], "deep")
            self.assertGreater(preds[-1]["chatter"]["raw_flips_1h"], preds[-1]["chatter"]["committed_transitions_1h"])
            self.assertGreaterEqual(preds[-1]["chatter"]["mean_entropy_1h"], 0.0)
            self.assertLessEqual(preds[-1]["chatter"]["mean_entropy_1h"], 1.0)

            # live_stage_override enforces >= 0.50 confidence floor
            mgr._live_pred["confidence"] = 0.48
            self.assertIsNone(mgr.live_stage_override(mgr._live_pred["updated_at_ts"]))
            mgr._live_pred["confidence"] = 0.52
            self.assertEqual(mgr.live_stage_override(mgr._live_pred["updated_at_ts"])[0], "deep")

            # >= 2h session gap resets ring & chatter counters cleanly
            ts_later = base_ms + 3 * 3600 * 1000
            mgr.feed_raw_event({"t": "piezo", "ts": ts_later + 500, "hz": 100, "l": [0] * 1200, "r": p_vals})
            mgr.feed_raw_event({"t": "cap", "ts": ts_later + 1000, "z": [1000] * 6, "lp": False, "rp": True})
            ts_later2 = ts_later + 30_000
            r_p = mgr.feed_raw_event({"t": "piezo", "ts": ts_later2 + 500, "hz": 100, "l": [0] * 1200, "r": p_vals})
            r_c = mgr.feed_raw_event({"t": "cap", "ts": ts_later2 + 1000, "z": [1000] * 6, "lp": False, "rp": True})
            reset_pred = r_p if r_p is not None else r_c
            self.assertIsNotNone(reset_pred)
            self.assertEqual(reset_pred["chatter"]["window_epochs"], 1)
            self.assertEqual(reset_pred["chatter"]["session_raw_flips"], 0)
            self.assertEqual(reset_pred["chatter"]["session_committed_transitions"], 0)

    def test_overlapping_workout_dedup_and_mixed_type_reason_label(self):
        import fetch_google_health as ghealth

        now = datetime.datetime(2026, 12, 28, 5, 27, 51, tzinfo=datetime.timezone.utc)
        # Mirrors real multi-source Google Health response (Pixel Watch AZM + 0-AZM phone/app duplicates)
        exercises = [
            {
                "exercise": {
                    "interval": {"startTime": "2026-12-28T00:29:27Z", "endTime": "2026-12-28T00:54:12Z"},
                    "metricsSummary": {"activeZoneMinutes": 22.0},
                    "exerciseType": "EXERCISE_TYPE_WALKING",
                }
            },
            {
                "exercise": {
                    "interval": {"startTime": "2026-12-28T00:21:12Z", "endTime": "2026-12-28T01:09:32Z"},
                    "metricsSummary": {"activeZoneMinutes": 0.0},
                    "exerciseType": "EXERCISE_TYPE_WALKING",
                }
            },
            {
                "exercise": {
                    "interval": {"startTime": "2026-12-28T01:04:10Z", "endTime": "2026-12-28T01:53:45Z"},
                    "metricsSummary": {"activeZoneMinutes": 57.0},
                    "exerciseType": "EXERCISE_TYPE_STRENGTH_TRAINING",
                }
            },
            {
                "exercise": {
                    "interval": {"startTime": "2026-12-28T00:54:14Z", "endTime": "2026-12-28T01:55:19Z"},
                    "metricsSummary": {"activeZoneMinutes": 0.0},
                    "exerciseType": "EXERCISE_TYPE_STRENGTH_TRAINING",
                }
            },
            {
                "exercise": {
                    "interval": {"startTime": "2026-12-28T01:53:45Z", "endTime": "2026-12-28T02:23:20Z"},
                    "metricsSummary": {"activeZoneMinutes": 52.0},
                    "exerciseType": "EXERCISE_TYPE_WALKING",
                }
            },
        ]
        act = ghealth.summarize_activity(exercises, [], [], now_utc=now)
        self.assertEqual(len(act["workouts"]), 3)
        # 24.8 + 49.6 + 29.6 = 104.0m (not 213.3m with 0-AZM duplicates!)
        self.assertAlmostEqual(act["total_workout_mins_24h"], 104.0, delta=0.5)
        self.assertAlmostEqual(act["active_zone_mins_24h"], 131.0, delta=0.5)

        with tempfile.TemporaryDirectory() as td:
            b = SideBrain("right", Path(td) / "model-right.json")
            _, _, reason = b.compute_nudge(
                datetime.datetime(2026, 12, 27, 21, 30),
                "sleep",
                70.0,
                45.0,
                activity=act,
            )
            self.assertIn("3 workouts 104m", reason)
            self.assertNotIn("walking 104m", reason)

    def test_schedule_baseline_shift_recenters_bias_without_losing_sensitivities(self):
        with tempfile.TemporaryDirectory() as td:
            p = Path(td) / "model-right.json"
            b = SideBrain("right", p)
            b.sync_schedule_anchor(70.0, 67.0, 75.0)
            now = datetime.datetime(2026, 12, 27, 23, 0)
            # Learn +2F warmer bias and a cool room-warm sensitivity on 70/67/75 schedule
            for _ in range(10):
                b.on_explicit_feedback(2.0, "light", 70.0, 45.0, now)
                b.on_explicit_feedback(1.0, "deep", 76.0, 45.0, now)

            w_before = b.thermal.weights()
            self.assertGreater(float(w_before[0]), 0.5)

            # User raises schedule baseline by +2.0F across entry/deep/late (72/69/77)
            delta = b.sync_schedule_anchor(72.0, 69.0, 77.0)
            self.assertAlmostEqual(delta, 2.0, places=2)
            w_after = b.thermal.weights()
            # Bias shifts down by -2.0F while all relative weights (indices 1..) stay identical!
            self.assertAlmostEqual(float(w_after[0]), float(w_before[0]) - 2.0, places=4)
            self.assertTrue(np.allclose(w_after[1:], w_before[1:], atol=1e-6))

            # Roundtrip persistence preserves schedule_anchor
            b2 = SideBrain("right", p)
            self.assertEqual(b2.schedule_anchor, {"entry_f": 72.0, "deep_f": 69.0, "late_f": 77.0})

    def test_get_access_token_prefers_env_secret_over_stale_token_file(self):
        import os
        from unittest import mock

        import fetch_google_health as ghealth

        with tempfile.TemporaryDirectory() as td:
            tok_path = Path(td) / "token.json"
            tok_path.write_text(
                json.dumps(
                    {
                        "access_token": "expired-access",
                        "refresh_token": "rt-123",
                        "obtained_at": 0,
                        "expires_in": 3600,
                        "client_id": "old-cid",
                        "client_secret": "old-secret",
                    }
                ),
                encoding="utf-8",
            )
            captured = {}

            def fake_post_form(url, data):
                captured["url"] = url
                captured["data"] = dict(data)
                return {"access_token": "fresh-access", "expires_in": 3600}

            with (
                mock.patch.dict(
                    os.environ,
                    {
                        "GOOGLE_HEALTH_CLIENT_ID": "new-cid",
                        "GOOGLE_HEALTH_CLIENT_SECRET": "new-secret",
                    },
                ),
                mock.patch.object(ghealth, "post_form", side_effect=fake_post_form),
            ):
                tok = ghealth.get_access_token(None, None, tok_path)

            self.assertEqual(tok, "fresh-access")
            self.assertEqual(captured["data"]["client_id"], "new-cid")
            self.assertEqual(captured["data"]["client_secret"], "new-secret")
            saved = json.loads(tok_path.read_text(encoding="utf-8"))
            self.assertEqual(saved["client_id"], "new-cid")
            self.assertEqual(saved["client_secret"], "new-secret")

    def test_prometheus_metrics_renders_brain_health_stager_and_recorder(self):
        with tempfile.TemporaryDirectory() as td:
            d = Path(td)
            raw_dir = d / "raw"
            raw_dir.mkdir()
            arch = raw_dir / "nocturne-2026-12-29.jsonl.gz"
            arch.write_bytes(b"fake-gzip-payload-123456")

            brains = {s: SideBrain(s, d / f"model-{s}.json") for s in ("left", "right")}
            brains["right"].present = True
            brains["right"].last_pushed_offset = -1.25
            brains["right"].thermal.n_nights = 4
            brains["right"].thermal.n_explicit = 7
            brains["right"].thermal.n_implicit = 42

            hs = {s: GoogleHealthSync(d, d / f"token-{s}.json", side=s) for s in ("left", "right")}
            (d / "token-right.json").write_text('{"access_token":"tok"}', encoding="utf-8")
            hs["right"]._last_sync_at = "2026-12-29T18:00:00+00:00"
            hs["right"]._last_sleep_segments = 123
            hs["right"]._last_hr_samples = 456
            hs["right"]._activity = {
                "day_strain": 0.65,
                "late_workout": 0.2,
                "active_zone_mins_24h": 48.0,
                "steps_24h": 9200,
                "total_workout_mins_24h": 55.0,
            }

            stg = {s: StagerManager(d, raw_dir=raw_dir, side=s, target_nights=7) for s in ("left", "right")}
            stg["right"].inventory = {"archive_count": 3, "ready_count": 5, "target_nights": 7}
            stg["right"].active_model = {
                "nights_used": 7,
                "cv_metrics": {"macro_f1": 0.74, "acc_sleep_wake": 0.93},
                "heuristic_metrics": {"macro_f1": 0.52},
            }
            stg["right"]._live_pred = {
                "stage": "deep",
                "confidence": 0.86,
                "entropy": 0.21,
                "probs": {"awake": 0.02, "light": 0.1, "deep": 0.86, "rem": 0.02},
                "updated_at_ts": 1_798_600_000.0,
            }

            rt = BrainRuntimeMetrics(started_at=1_798_599_000.0)
            rt.set_ws_connected(True)
            rt.note_ws_event(1_798_600_010.0)
            rt.note_state_poll(True, 1_798_600_005.0)
            rt.note_nudge_pushed("right")

            body = render_prometheus_metrics(
                brains,
                hs,
                stg,
                runtime_metrics=rt,
                raw_dir=raw_dir,
                now_ts=1_798_600_020.0,
            )
            self.assertIn("nocturne_brain_uptime_seconds 1020\n", body)
            self.assertIn("nocturne_brain_pod_ws_connected 1\n", body)
            self.assertIn('nocturne_brain_nudges_pushed_total{side="right"} 1\n', body)
            self.assertIn("nocturne_recorder_archive_files 1\n", body)
            self.assertIn("nocturne_recorder_archive_bytes 24\n", body)
            self.assertIn("nocturne_recorder_latest_archive_mtime_timestamp_seconds ", body)
            self.assertIn('nocturne_brain_side_pushed_offset_fahrenheit{side="right"} -1.25\n', body)
            self.assertIn('nocturne_brain_side_nights{side="right"} 4\n', body)
            self.assertIn('nocturne_brain_health_connected{side="right"} 1\n', body)
            self.assertIn('nocturne_brain_health_connected{side="left"} 0\n', body)
            self.assertIn('nocturne_brain_health_active_zone_minutes_24h{side="right"} 48\n', body)
            self.assertIn('nocturne_brain_stager_ready_nights{side="right"} 5\n', body)
            self.assertIn('nocturne_brain_stager_active_macro_f1{side="right"} 0.74\n', body)
            self.assertIn('nocturne_brain_stager_heuristic_macro_f1{side="right"} 0.52\n', body)
            self.assertIn('nocturne_brain_stager_live_stage_prob{side="right",stage="deep"} 0.86\n', body)

    def test_unreadable_raw_dir_surfaces_error_instead_of_zero_archives(self):
        if os.geteuid() == 0:
            self.skipTest("root bypasses chmod 0000")
        with tempfile.TemporaryDirectory() as td:
            d = Path(td)
            raw_dir = d / "raw"
            raw_dir.mkdir()
            (raw_dir / "nocturne-2026-12-30.jsonl.gz").write_bytes(b"")
            mgr = StagerManager(d / "state", raw_dir=raw_dir, side="right", target_nights=7)
            mgr.inventory = {"side": "right", "archive_count": 4, "ready_count": 4, "target_nights": 7, "nights": []}
            os.chmod(raw_dir, 0o000)
            try:
                self.assertFalse(mgr.status_dict()["raw_dir_available"])
                res = mgr.scan_inventory()
                self.assertIsNone(res)
                st = mgr.status_dict()
                self.assertIsNotNone(st["last_error"])
                self.assertIn("scan failed:", st["last_error"])
                # Previous inventory should be preserved rather than overwritten with 0 archives
                self.assertEqual(st["inventory"]["archive_count"], 4)
            finally:
                os.chmod(raw_dir, 0o700)


if __name__ == "__main__":
    unittest.main()
