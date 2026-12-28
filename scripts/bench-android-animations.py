#!/usr/bin/env python3
"""Deterministic Android animation & transition benchmark (SurfaceFlinger --latency).

Measures real hardware presentation timestamps, GPU-ready intervals, queue wait,
and dropped 60/120Hz refresh periods across Chatter's main UI animations and
transitions on a connected Android device (default: Samsung Galaxy S9+).

Usage:
  python3 scripts/bench-android-animations.py run --serial <id> --label baseline --out bench_baseline.json
  python3 scripts/bench-android-animations.py compare bench_baseline.json bench_after.json
"""
import argparse
import json
import os
import subprocess
import sys
import time
from datetime import datetime, timezone

DEFAULT_SERIAL = "269cda8092217ece"
PKG = "com.chatter.client"


def adb(serial, *args, check=True):
    cmd = ["adb", "-s", serial, *args]
    res = subprocess.run(cmd, capture_output=True, text=True)
    if check and res.returncode != 0:
        raise RuntimeError(f"adb {' '.join(args)} failed: {res.stderr.strip()}")
    return res.stdout


def ensure_foreground(serial):
    out = adb(serial, "shell", "dumpsys window | grep -E 'mCurrentFocus|mFocusedApp'")
    if PKG not in out:
        adb(serial, "shell", f"am start -n {PKG}/.MainActivity")
        time.sleep(1.2)
        out = adb(serial, "shell", "dumpsys window | grep -E 'mCurrentFocus|mFocusedApp'")
        if PKG not in out:
            raise RuntimeError(f"{PKG} is not in foreground: {out.strip()}")


def find_layer(serial):
    ensure_foreground(serial)
    out = adb(serial, "shell", "dumpsys SurfaceFlinger --list")
    matches = [
        line.strip()
        for line in out.splitlines()
        if line.strip().startswith(f"SurfaceView - {PKG}/")
    ]
    if not matches:
        raise RuntimeError(f"No SurfaceView layer found for {PKG}")
    # Prefer the newest/last SurfaceView instance if multiple exist
    return matches[-1]


def sf_latency(serial, layer):
    out = adb(serial, "shell", f"dumpsys SurfaceFlinger --latency '{layer}'")
    lines = [l.strip() for l in out.splitlines() if l.strip()]
    if not lines:
        return 16_666_666, []
    try:
        refresh = int(lines[0])
    except ValueError:
        refresh = 16_666_666
    frames = []
    for line in lines[1:]:
        parts = line.split()
        if len(parts) < 3:
            continue
        try:
            desired, actual, ready = int(parts[0]), int(parts[1]), int(parts[2])
        except ValueError:
            continue
        if actual <= 0 or actual >= (1 << 62):
            continue
        frames.append((desired, actual, ready))
    return refresh, frames


def sf_clear(serial, layer):
    adb(serial, "shell", f"dumpsys SurfaceFlinger --latency-clear '{layer}'")


def capture_screen(serial, path):
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "wb") as f:
        res = subprocess.run(
            ["adb", "-s", serial, "exec-out", "screencap", "-p"],
            stdout=f,
            stderr=subprocess.PIPE,
        )
    if res.returncode != 0:
        raise RuntimeError(f"screencap failed: {res.stderr.decode(errors='replace')}")


def measure_gesture(serial, layer, name, shell_cmd, settle_s=0.85):
    """Clear SF buffer, wait idle, execute gesture, wait settle_s, parse real frames."""
    sf_clear(serial, layer)
    time.sleep(0.08)
    _, pre = sf_latency(serial, layer)
    last_pre = pre[-1][1] if pre else 0

    t0 = time.monotonic()
    adb(serial, "shell", shell_cmd)
    time.sleep(settle_s)
    elapsed_ms = (time.monotonic() - t0) * 1000.0

    refresh, post = sf_latency(serial, layer)
    new_frames = [f for f in post if f[1] > last_pre]

    gaps_ms = []
    gpu_ready_ms = []
    queue_wait_ms = []
    for i, (desired, actual, ready) in enumerate(new_frames):
        if desired > 0 and ready > desired and ready < (1 << 62):
            gpu_ready_ms.append((ready - desired) / 1e6)
        if ready > 0 and actual >= ready and ready < (1 << 62):
            queue_wait_ms.append((actual - ready) / 1e6)
        if i > 0:
            g = (actual - new_frames[i - 1][1]) / 1e6
            # Filter long idle pauses (>500ms) between distinct animations
            if g < 500.0:
                gaps_ms.append(g)

    ref_ms = refresh / 1e6
    dropped_refreshes = sum(max(0, round(g / ref_ms) - 1) for g in gaps_ms)
    span_ms = (new_frames[-1][1] - new_frames[0][1]) / 1e6 if len(new_frames) >= 2 else 0.0

    return {
        "name": name,
        "refresh_ms": round(ref_ms, 3),
        "frames": len(new_frames),
        "span_ms": round(span_ms, 2),
        "gaps_ms": [round(g, 2) for g in gaps_ms],
        "gpu_ready_ms": [round(x, 2) for x in gpu_ready_ms],
        "queue_wait_ms": [round(x, 2) for x in queue_wait_ms],
        "over_20ms": sum(1 for g in gaps_ms if g > 20.0),
        "over_25ms": sum(1 for g in gaps_ms if g > 25.0),
        "over_33ms": sum(1 for g in gaps_ms if g > 33.5),
        "over_50ms": sum(1 for g in gaps_ms if g > 50.0),
        "dropped_refreshes": dropped_refreshes,
        "wall_ms": round(elapsed_ms, 1),
    }


def pct(vals, p):
    if not vals:
        return 0.0
    s = sorted(vals)
    idx = min(len(s) - 1, max(0, int(round((p / 100.0) * (len(s) - 1)))))
    return s[idx]


def summarize(records):
    by_name = {}
    for r in records:
        by_name.setdefault(r["name"], []).append(r)

    summary = {}
    for name, runs in by_name.items():
        all_gaps = [g for r in runs for g in r["gaps_ms"]]
        all_gpu = [x for r in runs for x in r["gpu_ready_ms"]]
        all_q = [x for r in runs for x in r["queue_wait_ms"]]
        total_frames = sum(r["frames"] for r in runs)
        total_gaps = len(all_gaps)
        over20 = sum(r["over_20ms"] for r in runs)
        over25 = sum(r["over_25ms"] for r in runs)
        over33 = sum(r["over_33ms"] for r in runs)
        over50 = sum(r["over_50ms"] for r in runs)
        dropped = sum(r["dropped_refreshes"] for r in runs)
        summary[name] = {
            "runs": len(runs),
            "frames": total_frames,
            "gaps": total_gaps,
            "p50_ms": round(pct(all_gaps, 50), 2),
            "p95_ms": round(pct(all_gaps, 95), 2),
            "max_ms": round(max(all_gaps), 2) if all_gaps else 0.0,
            "over20": over20,
            "over25": over25,
            "over33": over33,
            "over50": over50,
            "jank_pct": round((100.0 * over25 / total_gaps), 1) if total_gaps else 0.0,
            "dropped_refreshes": dropped,
            "gpu_p50_ms": round(pct(all_gpu, 50), 2),
            "gpu_p95_ms": round(pct(all_gpu, 95), 2),
            "gpu_max_ms": round(max(all_gpu), 2) if all_gpu else 0.0,
            "qwait_p50_ms": round(pct(all_q, 50), 2),
        }
    return summary


def run_suite(serial, layer, trials=3, screenshots_dir=None):
    """Run all 11 real UI transitions on 1440x2960 S9+ layout."""
    records = []

    def do(name, cmd, settle=0.80, record=True):
        r = measure_gesture(serial, layer, name, cmd, settle_s=settle)
        if record:
            records.append(r)
        return r

    # Normalize to Chats tab
    ensure_foreground(serial)
    adb(serial, "shell", "input tap 210 2815")
    time.sleep(0.7)
    if screenshots_dir:
        capture_screen(serial, os.path.join(screenshots_dir, "01_chats.png"))

    # T1: Create FAB popup open / close (1 warmup + trials measured)
    for i in range(trials + 1):
        rec = i > 0
        do("T1_create_open", "input tap 1260 2530", settle=0.75, record=rec)
        if i == 0 and screenshots_dir:
            capture_screen(serial, os.path.join(screenshots_dir, "02_create_menu.png"))
        do("T1_create_close", "input keyevent KEYCODE_BACK", settle=0.65, record=rec)

    # T2: Bottom dock tab switches (trials loops)
    for _ in range(trials):
        do("T2_tab_calls", "input tap 550 2815", settle=0.65)
        do("T2_tab_contacts", "input tap 890 2815", settle=0.65)
        do("T2_tab_profile", "input tap 1230 2815", settle=0.65)
        do("T2_tab_chats", "input tap 210 2815", settle=0.65)

    # T3: Chat open & back slide (Alex S25 row)
    for i in range(trials + 1):
        rec = i > 0
        do("T3_chat_open", "input tap 600 710", settle=0.85, record=rec)
        if i == 0 and screenshots_dir:
            capture_screen(serial, os.path.join(screenshots_dir, "03_chat_open.png"))
        do("T3_chat_back", "input keyevent KEYCODE_BACK", settle=0.75, record=rec)

    # Enter Alex S25 for in-chat transitions T4..T8
    ensure_foreground(serial)
    adb(serial, "shell", "input tap 600 710")
    time.sleep(0.85)

    # T4: Chat header menu open / close
    for i in range(trials + 1):
        rec = i > 0
        do("T4_hdr_menu_open", "input tap 1305 210", settle=0.70, record=rec)
        if i == 0 and screenshots_dir:
            capture_screen(serial, os.path.join(screenshots_dir, "04_hdr_menu.png"))
        do("T4_hdr_menu_close", "input keyevent KEYCODE_BACK", settle=0.65, record=rec)

    # T5: Emoji drawer open / close
    for i in range(trials + 1):
        rec = i > 0
        do("T5_emoji_open", "input tap 125 2820", settle=0.80, record=rec)
        if i == 0 and screenshots_dir:
            capture_screen(serial, os.path.join(screenshots_dir, "05_emoji_drawer.png"))
        do("T5_emoji_close", "input keyevent KEYCODE_BACK", settle=0.70, record=rec)

    # T6: Attach sheet open / close (dismisses via backdrop tap, NOT Back)
    for i in range(trials + 1):
        rec = i > 0
        do("T6_attach_open", "input tap 1140 2820", settle=0.70, record=rec)
        if i == 0 and screenshots_dir:
            capture_screen(serial, os.path.join(screenshots_dir, "06_attach_sheet.png"))
        do("T6_attach_close", "input tap 720 1200", settle=0.60, record=rec)

    # T7: Message long-press context menu open / close
    for i in range(trials + 1):
        rec = i > 0
        do("T7_msg_ctx_open", "input swipe 900 825 900 825 600", settle=0.70, record=rec)
        if i == 0 and screenshots_dir:
            capture_screen(serial, os.path.join(screenshots_dir, "07_msg_ctx.png"))
        do("T7_msg_ctx_close", "input keyevent KEYCODE_BACK", settle=0.65, record=rec)

    # T8: Chat message scroll flings
    for _ in range(trials):
        do("T8_chat_scroll", "input swipe 720 1900 720 750 120", settle=0.85)
        do("T8_chat_scroll", "input swipe 720 850 720 2000 120", settle=0.85)

    # Return to Chats
    adb(serial, "shell", "input keyevent KEYCODE_BACK")
    time.sleep(0.85)
    ensure_foreground(serial)

    # T9: Unified Search expand / retract
    for i in range(trials + 1):
        rec = i > 0
        do("T9_search_open", "input tap 600 190", settle=0.95, record=rec)
        if i == 0 and screenshots_dir:
            capture_screen(serial, os.path.join(screenshots_dir, "08_search.png"))
        # Dismiss soft keyboard first, then close search palette
        adb(serial, "shell", "input keyevent KEYCODE_BACK")
        time.sleep(0.55)
        do("T9_search_close", "input keyevent KEYCODE_BACK", settle=0.80, record=rec)

    # T10: New Channel bottom-sheet modal open / close
    for i in range(trials + 1):
        rec = i > 0
        adb(serial, "shell", "input tap 1260 2530")
        time.sleep(0.70)
        do("T10_modal_open", "input tap 850 2080", settle=0.90, record=rec)
        if i == 0 and screenshots_dir:
            capture_screen(serial, os.path.join(screenshots_dir, "09_modal_new_channel.png"))
        do("T10_modal_close", "input keyevent KEYCODE_BACK", settle=0.80, record=rec)

    # T11: Profile -> Settings open / close
    adb(serial, "shell", "input tap 1230 2815")
    time.sleep(0.75)
    for i in range(trials + 1):
        rec = i > 0
        do("T11_settings_open", "input tap 720 2090", settle=0.90, record=rec)
        if i == 0 and screenshots_dir:
            capture_screen(serial, os.path.join(screenshots_dir, "10_settings.png"))
        do("T11_settings_close", "input keyevent KEYCODE_BACK", settle=0.80, record=rec)

    # Return cleanly to Chats
    adb(serial, "shell", "input tap 210 2815")
    time.sleep(0.50)

    # Sanity check: every transition must have observed frames
    summary = summarize(records)
    zero_frame = [k for k, v in summary.items() if v["frames"] == 0]
    if zero_frame:
        print(f"WARNING: zero frames recorded for: {zero_frame}", file=sys.stderr)
    return records, summary


def print_table(summary):
    hdr = (
        f"{'Transition':<20} {'Frms':>4} {'Gaps':>4} {'p50':>6} {'p95':>6} {'max':>6} "
        f"{'>25':>4} {'>33':>4} {'>50':>4} {'Jank%':>6} {'Drop':>4} {'GPU50':>6} {'GPU95':>6} {'GPUmx':>6}"
    )
    print(hdr)
    print("-" * len(hdr))
    tot_gaps = tot_o25 = tot_o33 = tot_o50 = tot_drop = 0
    for name, s in summary.items():
        tot_gaps += s["gaps"]
        tot_o25 += s["over25"]
        tot_o33 += s["over33"]
        tot_o50 += s["over50"]
        tot_drop += s["dropped_refreshes"]
        print(
            f"{name:<20} {s['frames']:>4} {s['gaps']:>4} "
            f"{s['p50_ms']:>6.2f} {s['p95_ms']:>6.2f} {s['max_ms']:>6.2f} "
            f"{s['over25']:>4} {s['over33']:>4} {s['over50']:>4} "
            f"{s['jank_pct']:>5.1f}% {s['dropped_refreshes']:>4} "
            f"{s['gpu_p50_ms']:>6.2f} {s['gpu_p95_ms']:>6.2f} {s['gpu_max_ms']:>6.2f}"
        )
    print("-" * len(hdr))
    jank_all = (100.0 * tot_o25 / tot_gaps) if tot_gaps else 0.0
    print(
        f"{'TOTAL':<20} {'':>4} {tot_gaps:>4} {'':>6} {'':>6} {'':>6} "
        f"{tot_o25:>4} {tot_o33:>4} {tot_o50:>4} {jank_all:>5.1f}% {tot_drop:>4}"
    )


def compare(base_path, cand_path):
    base = json.load(open(base_path))
    cand = json.load(open(cand_path))
    bs = base["summary"]
    cs = cand["summary"]
    print(f"Baseline : {base.get('label')} ({base_path})")
    print(f"Candidate: {cand.get('label')} ({cand_path})")
    hdr = (
        f"{'Transition':<20} {'Jank% (B->C)':>15} {'Drop (B->C)':>13} "
        f"{'p95ms (B->C)':>15} {'GPU50 (B->C)':>15} {'GPU95 (B->C)':>15}"
    )
    print(hdr)
    print("-" * len(hdr))
    b_o25 = c_o25 = b_gaps = c_gaps = b_drop = c_drop = 0
    for k in sorted(set(bs) | set(cs)):
        b = bs.get(k, {})
        c = cs.get(k, {})
        b_o25 += b.get("over25", 0)
        c_o25 += c.get("over25", 0)
        b_gaps += b.get("gaps", 0)
        c_gaps += c.get("gaps", 0)
        b_drop += b.get("dropped_refreshes", 0)
        c_drop += c.get("dropped_refreshes", 0)
        print(
            f"{k:<20} "
            f"{b.get('jank_pct',0):>5.1f}% -> {c.get('jank_pct',0):>5.1f}% "
            f"{b.get('dropped_refreshes',0):>4} -> {c.get('dropped_refreshes',0):>4}   "
            f"{b.get('p95_ms',0):>5.1f} -> {c.get('p95_ms',0):>5.1f}  "
            f"{b.get('gpu_p50_ms',0):>5.1f} -> {c.get('gpu_p50_ms',0):>5.1f}  "
            f"{b.get('gpu_p95_ms',0):>5.1f} -> {c.get('gpu_p95_ms',0):>5.1f}"
        )
    print("-" * len(hdr))
    bj = (100.0 * b_o25 / b_gaps) if b_gaps else 0.0
    cj = (100.0 * c_o25 / c_gaps) if c_gaps else 0.0
    print(
        f"{'TOTAL':<20} {bj:>5.1f}% -> {cj:>5.1f}% "
        f"{b_drop:>4} -> {c_drop:>4}   "
        f"(over25: {b_o25} -> {c_o25}, dropped delta: {c_drop - b_drop:+d})"
    )


def main():
    ap = argparse.ArgumentParser(description="Android SurfaceFlinger animation benchmark")
    sub = ap.add_subparsers(dest="cmd", required=True)

    run_p = sub.add_parser("run", help="Execute benchmark on device")
    run_p.add_argument("--serial", default=DEFAULT_SERIAL)
    run_p.add_argument("--label", default="run")
    run_p.add_argument("--trials", type=int, default=3)
    run_p.add_argument("--out", required=True)
    run_p.add_argument("--screenshots", default=None)

    cmp_p = sub.add_parser("compare", help="Compare baseline and candidate JSON")
    cmp_p.add_argument("baseline")
    cmp_p.add_argument("candidate")

    args = ap.parse_args()
    if args.cmd == "compare":
        compare(args.baseline, args.candidate)
        return

    layer = find_layer(args.serial)
    model = adb(args.serial, "shell", "getprop ro.product.model").strip()
    ver = adb(args.serial, "shell", f"dumpsys package {PKG} | grep -E 'versionCode|versionName'").strip()
    print(f"[{args.label}] Device: {model} ({args.serial})")
    print(f"[{args.label}] Layer : {layer}")
    print(f"[{args.label}] App   : {ver}")

    records, summary = run_suite(args.serial, layer, trials=args.trials, screenshots_dir=args.screenshots)
    print_table(summary)

    payload = {
        "label": args.label,
        "timestamp_utc": datetime.now(timezone.utc).isoformat(),
        "device": model,
        "serial": args.serial,
        "layer": layer,
        "package": ver,
        "trials": args.trials,
        "summary": summary,
        "records": records,
    }
    os.makedirs(os.path.dirname(os.path.abspath(args.out)), exist_ok=True)
    with open(args.out, "w") as f:
        json.dump(payload, f, indent=2)
    print(f"Saved: {args.out}")


if __name__ == "__main__":
    main()
