"""Replay recorded agent requests against llama-server, one server config at a time.

Traces are JSONL written by agent-serving-bench's record/proxy.py. Requests go out one after
another in recorded order, at temperature 0, with their recorded bodies, so every config sees
the same prompts and the prompt cache behaves as it does for the agent. Each config gets a
fresh server for every trace, so an n-gram pool cannot have seen the answers already.

    python spec_replay.py --configs base,simple --traces evals.jsonl --out results.json \\
        --server llama-server.exe --lib-dir <its CUDA libraries> --model model.gguf
"""

import argparse
import json
import os
import subprocess
import time
import urllib.request
from pathlib import Path

CONFIGS = {
    "base": [],
    # A second plain run: its difference from "base" is the noise floor.
    "base2": [],
    "simple": ["--spec-type", "ngram-simple", "--spec-draft-n-max", "64"],
    "simple-8-16": ["--spec-type", "ngram-simple", "--spec-draft-n-max", "16",
                    "--spec-ngram-simple-size-n", "8", "--spec-ngram-simple-size-m", "16"],
    "map-k": ["--spec-type", "ngram-map-k", "--spec-draft-n-max", "64"],
    "map-k-8-16": ["--spec-type", "ngram-map-k", "--spec-draft-n-max", "16",
                   "--spec-ngram-map-k-size-n", "8", "--spec-ngram-map-k-size-m", "16"],
    "mod": ["--spec-type", "ngram-mod"],
}


def start(config, log, a):
    env = {**os.environ, "PATH": f"{a.lib_dir};{os.environ['PATH']}"} if a.lib_dir else None
    cmd = [a.server, "-m", a.model, "--alias", "qwen/qwen3.5-9b", "--host", "127.0.0.1", "--port", str(a.port),
           "-ngl", "99", "-c", "32768", "-np", "1", "--jinja", *CONFIGS[config]]
    proc = subprocess.Popen(cmd, env=env, stdout=log, stderr=subprocess.STDOUT)
    for _ in range(120):
        if proc.poll() is not None:
            raise RuntimeError(f"{config}: server exited with {proc.returncode}, see {log.name}")
        try:
            if urllib.request.urlopen(f"http://127.0.0.1:{a.port}/health", timeout=2).status == 200:
                return proc
        except OSError:
            time.sleep(0.5)
    proc.kill()
    raise RuntimeError(f"{config}: server not ready, see {log.name}")


def send(body, port):
    body = {**body, "temperature": 0, "stream": False}
    body.pop("stream_options", None)
    req = urllib.request.Request(f"http://127.0.0.1:{port}/v1/chat/completions", json.dumps(body).encode(),
                                 {"Content-Type": "application/json"})
    t = time.perf_counter()
    with urllib.request.urlopen(req, timeout=600) as r:
        v = json.loads(r.read())
    wall = time.perf_counter() - t
    m, tm = v["choices"][0]["message"], v["timings"]
    calls = [(c["function"]["name"], c["function"]["arguments"]) for c in m.get("tool_calls") or []]
    return {"wall_s": wall, "prefill_ms": tm["prompt_ms"], "decode_ms": tm["predicted_ms"], "out": tm["predicted_n"],
            "prompt": tm["prompt_n"], "cached": tm.get("cache_n", 0), "drafted": tm.get("draft_n", 0),
            "accepted": tm.get("draft_n_accepted", 0), "text": m.get("content") or "", "calls": calls}


def main():
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("--configs", default="base,simple")
    p.add_argument("--traces", nargs="+", required=True)
    p.add_argument("--out", required=True)
    p.add_argument("--server", required=True, help="llama-server executable")
    p.add_argument("--lib-dir", help="folder with the libraries it needs (CUDA)")
    p.add_argument("--model", required=True, help="GGUF file")
    p.add_argument("--port", type=int, default=8090)
    a = p.parse_args()
    out = Path(a.out)
    results = json.loads(out.read_text("utf-8")) if out.exists() else {}
    for config in a.configs.split(","):
        for trace in a.traces:
            bodies = [json.loads(x)["body"] for x in Path(trace).read_text("utf-8").splitlines()]
            name = Path(trace).stem
            with open(out.with_name(f"server-{config}-{name}.log"), "w") as log:
                proc = start(config, log, a)
                try:
                    # Untimed warm-up on an unrelated prompt.
                    send({"messages": [{"role": "user", "content": "Count to 20."}], "max_tokens": 64}, a.port)
                    rows = [send(b, a.port) for b in bodies]
                finally:
                    proc.terminate()
                    proc.wait()
            results[f"{config}/{name}"] = rows
            out.write_text(json.dumps(results), "utf-8")
            n, dec = sum(r["out"] for r in rows), sum(r["decode_ms"] for r in rows) / 1000
            dr, ac = sum(r["drafted"] for r in rows), sum(r["accepted"] for r in rows)
            base = results.get(f"base/{name}")
            same = sum((r["text"], [list(c) for c in r["calls"]]) == (b["text"], [list(c) for c in b["calls"]])
                       for r, b in zip(rows, base)) if base else 0
            print(f"{config:12} {name:12} wall {sum(r['wall_s'] for r in rows):6.1f}s  prefill "
                  f"{sum(r['prefill_ms'] for r in rows) / 1000:5.1f}s  decode {dec:6.1f}s  {n:6} tok  {n / dec:5.1f} tok/s  "
                  f"drafted {dr:5} accepted {ac / dr if dr else 0:4.0%}  same as base {same}/{len(rows)}", flush=True)


if __name__ == "__main__":
    main()
