#!/usr/bin/env python3
"""Turns bench/results/*.json (oha output) and *.resources.txt into markdown tables."""
import glob, json, os, re, statistics, sys

R = os.path.join(os.path.dirname(__file__), "results")

def load(tag):
    p = f"{R}/{tag}.json"
    if not os.path.exists(p):
        return None
    d = json.load(open(p))
    s, l = d["summary"], d["latencyPercentiles"]
    ok = sum(v for k, v in d["statusCodeDistribution"].items() if k.startswith("2"))
    # "aborted due to deadline" is oha cancelling in-flight requests at the end of -z; not an error.
    tot = sum(d["statusCodeDistribution"].values()) + sum(v for k, v in d.get("errorDistribution", {}).items() if "deadline" not in k)
    res = resources(tag)
    return dict(p50=l["p50"] * 1000, p99=l["p99"] * 1000, rps=s["requestsPerSec"], ok=ok, total=tot, **res)

def mb(x):
    m = re.match(r"([\d.]+)\s*([KMG]i?B)", x)
    v = float(m.group(1)); u = m.group(2)[0]
    return v * {"K": 1 / 1024, "M": 1, "G": 1024}[u]

def resources(tag):
    p = f"{R}/{tag}.resources.txt"
    rss, cpu = [], []
    if os.path.exists(p):
        for line in open(p):
            parts = line.split()
            try:
                if "%" in line:  # docker stats: "12.3% 456MiB / 7.6GiB"
                    cpu.append(float(parts[0].rstrip("%"))); rss.append(mb(parts[1]))
                elif len(parts) == 2:  # ps: rss(KB) %cpu
                    rss.append(float(parts[0]) / 1024); cpu.append(float(parts[1]))
            except Exception:
                pass
    return dict(rss=max(rss) if rss else None, cpu=statistics.mean(cpu) if cpu else None)

def f(x, d=1):
    return "-" if x is None else f"{x:.{d}f}"

def table(mode, lat, targets, concs):
    base = {c: load(f"direct-{mode}-lat{lat}-c{c}") for c in concs}
    print(f"| Target | Conc. | p50 ms | p99 ms | +p50 ms | +p99 ms | RPS | Non-2xx / failed | Peak RSS MB | Avg CPU % |")
    print("|---|---|---|---|---|---|---|---|---|---|")
    for t in targets:
        for c in concs:
            r = load(f"{t}-{mode}-lat{lat}-c{c}")
            if not r:
                continue
            b = base.get(c)
            dp50 = None if t == "direct" or not b else r["p50"] - b["p50"]
            dp99 = None if t == "direct" or not b else r["p99"] - b["p99"]
            print(f"| {t} | {c} | {f(r['p50'])} | {f(r['p99'])} | {f(dp50)} | {f(dp99)} | {f(r['rps'],0)} | {r['total']-r['ok']} | {f(r['rss'],0)} | {f(r['cpu'],0)} |")

if __name__ == "__main__":
    for mode, lat, concs, targets in [
        ("json", 200, [10, 50, 200, 500], ["direct", "gateway", "litellm", "litellm-4w"]),
        ("stream", 200, [10, 50, 200, 500], ["direct", "gateway", "litellm", "litellm-4w"]),
        ("json", 0, [50, 200], ["direct", "gateway", "litellm", "litellm-4w"]),
        ("json", 200, [10, 50, 200, 500], ["gateway-cache"]),
    ]:
        print(f"\n### mode={mode}, mock latency={lat} ms\n")
        table(mode, lat, targets, concs)
