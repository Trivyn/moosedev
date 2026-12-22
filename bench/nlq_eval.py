"""Score query answer quality and measure latency and token usage through MOOSEDev MCP.

Each queries.jsonl row supplies expected and stale text markers. Score the answer
body independently of its trace: schema and algebra queries can succeed with
zero triples walked. The markers are a heuristic for answer correctness.

By default, connect to an existing daemon with --data-dir DIR. For a controlled
comparison, use --stdio with a private data directory containing a copy of kg.nq.
Select the binary with MOOSEDEV_BIN, set --assist-level to 0, 1, or 2, and use
--output FILE to preserve every answer, trace, grade, and timing as JSONL.
"""
import argparse
import asyncio
import json
import math
import os
import re
import statistics
import sys
import time
from collections import Counter
from contextlib import nullcontext
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import config  # noqa: E402
from mcp import ClientSession, StdioServerParameters  # noqa: E402
from mcp.client.stdio import stdio_client  # noqa: E402

BUCKETS = ["correct", "wrong", "unresolved", "clarified", "refused", "error"]
SYM = {"correct": "OK", "wrong": "WRONG", "unresolved": "MISS",
       "clarified": "CLAR", "refused": "REFUSE", "error": "ERROR"}


def env(data_dir: str) -> dict:
    return {"MOOSEDEV_DATA_DIR": data_dir, "MOOSEDEV_ONTOLOGY_DIR": config.ONTOLOGY_DIR,
            "MOOSEDEV_NO_AUTOSPAWN": "1", "MOOSEDEV_LLM_BASE_URL": config.LLM_BASE_URL,
            "MOOSEDEV_LLM_API_KEY": config.LLM_API_KEY, "MOOSEDEV_LLM_MODEL": config.NLQ_MODEL}


def split_response(response: str) -> tuple[str, str]:
    answer, _, trace = response.partition("\n\n--- reasoning trace ---\n")
    answer = re.sub(r"\n\n\(confidence: [^\n]*\)\s*$", "", answer)
    return answer, trace


def grade(q: dict, ans: str, trace: str, is_error: bool = False) -> dict:
    fallback_disclosed = "FALLBACK MODE" in ans or "LLMSensor-ContextGraphAnswer" in trace
    body = ans.partition("\n\n")[2] if ans.startswith("⚠ FALLBACK MODE") else ans
    low = body.lower().strip()
    reading = re.sub(r"^(?:(?:query failed|graph walk failed|query error): )+", "", low)
    m = re.search(r"triples walked:\s*(\d+)", trace)
    walked = int(m.group(1)) if m else 0
    hit = [k for k in q.get("expect_any", []) if k.lower() in low]
    leak = [k for k in q.get("avoid", []) if k.lower() in low]
    iri = q.get("expect_iri") or ""
    iri_cited = bool(iri) and iri in body
    if "needs clarification" in low:
        bucket = "clarified"
    elif reading.startswith(("moose cannot answer", "moose could not read", "i cannot answer",
                             "i can't answer", "algebra_unbuilt:", "unable to answer",
                             "i can't tell what", "i couldn't identify", "i could not identify",
                             "i could not bind", "i couldn't bind", "i could not regularize")):
        bucket = "refused"
    elif is_error:
        bucket = "error"
    elif not low or low.startswith(("no results", "no matching", "no relevant",
                                    "could not resolve", "no entities",
                                    "the provided records do not contain information")):
        bucket = "unresolved"
    elif hit and not leak:
        bucket = "correct"
    else:
        bucket = "wrong"
    return {"bucket": bucket, "walked": walked, "hit": hit, "leak": leak,
            "iri_cited": iri_cited, "is_error": is_error,
            "fallback_disclosed": fallback_disclosed}


def trace_metrics(trace: str) -> dict:
    tokens = re.search(r"tokens: prompt=(\d+) completion=(\d+)", trace)
    total = re.search(r"^total: ([\d.]+)ms", trace, re.MULTILINE)
    return {
        "engine_ms": float(total.group(1)) if total else None,
        "prompt_tokens": int(tokens.group(1)) if tokens else None,
        "completion_tokens": int(tokens.group(2)) if tokens else None,
    }


async def main() -> None:
    ap = argparse.ArgumentParser()
    ap.add_argument("--data-dir")
    ap.add_argument("--queries", default=str(Path(__file__).resolve().parent / "nlq_eval" / "queries.jsonl"))
    ap.add_argument("--stdio", action="store_true", help="launch a dedicated MCP process for this run")
    ap.add_argument("--assist-level", choices=(0, 1, 2), type=int,
                    help="set the dedicated process's LLM assist level")
    ap.add_argument("--output", type=Path, help="write per-query responses and metrics as JSONL")
    args = ap.parse_args()
    if args.stdio and args.data_dir is None:
        ap.error("--stdio requires --data-dir to select the dedicated store")
    if args.assist_level is not None and not args.stdio:
        ap.error("--assist-level requires --stdio; connected daemons have their own configuration")

    qs = [json.loads(l) for l in Path(args.queries).read_text().splitlines() if l.strip()]
    data_dir = str(Path(args.data_dir or config.REPO / ".moosedev").resolve())
    server_env = {**os.environ, **env(data_dir)}
    if args.assist_level is not None:
        server_env["MOOSEDEV_LLM_ASSIST_LEVEL"] = str(args.assist_level)
    params = StdioServerParameters(command=config.MOOSEDEV_BIN,
                                   args=[] if args.stdio else ["--connect"],
                                   env=server_env, cwd=data_dir if args.stdio else None)
    metadata = {"binary": config.MOOSEDEV_BIN, "data_dir": data_dir,
                "transport": "stdio" if args.stdio else "connect",
                "assist_level": args.assist_level,
                "llm_model": config.NLQ_MODEL if args.stdio else None}
    rows = []
    with args.output.open("w") if args.output else nullcontext() as output:
        async with stdio_client(params) as (r, w):
            async with ClientSession(r, w) as s:
                await s.initialize()
                for q in qs:
                    started = time.perf_counter()
                    try:
                        result = await s.call_tool("query", {"question": q["query"]})
                        response = "\n".join(c.text for c in result.content if c.type == "text")
                        is_error = getattr(result, "is_error", getattr(result, "isError", False))
                    except Exception as e:
                        response = f"ERROR: {e}"
                        is_error = True
                    elapsed_ms = (time.perf_counter() - started) * 1000
                    answer, trace = split_response(response)
                    row = {**q, **metadata, **grade(q, answer, trace, is_error), **trace_metrics(trace),
                           "answer": answer, "trace": trace, "response": response,
                           "latency_ms": elapsed_ms}
                    rows.append(row)
                    if output:
                        output.write(json.dumps(row, ensure_ascii=False) + "\n")
                        output.flush()

    n = len(rows)
    print(f"\n=== NLQ eval: {n} queries on {data_dir} ===")
    print(f"{'id':<24}{'intent':<9}{'bucket':<8}{'walk':>5}{'ms':>10}  markers / iri")
    cnt, by_intent = Counter(), {}
    for g in rows:
        cnt[g["bucket"]] += 1
        by_intent.setdefault(g["intent"], Counter())[g["bucket"]] += 1
        mk = "+".join(g["hit"]) or "-"
        if g["leak"]:
            mk += f"  STALE:{'+'.join(g['leak'])}"
        if g["iri_cited"]:
            mk += "  [iri✓]"
        print(f"{g['id']:<24}{g['intent']:<9}{SYM[g['bucket']]:<8}{g['walked']:>5}{g['latency_ms']:>10.1f}  {mk}")

    print("\n--- buckets ---")
    for b in BUCKETS:
        print(f"  {b:<11}{cnt[b]:>3}/{n}  ({100 * cnt[b] // n if n else 0}%)")
    fallback_passes = sum(g["bucket"] == "correct" and g["fallback_disclosed"] for g in rows)
    print(f"  marker passes with disclosed fallback: {fallback_passes}/{cnt['correct']}")
    print("\n--- by intent ---")
    for it, c in sorted(by_intent.items()):
        print(f"  {it:<10} " + "  ".join(f"{b}={c[b]}" for b in BUCKETS if c[b]))
    if rows:
        latencies = sorted(g["latency_ms"] for g in rows)
        p95 = latencies[math.ceil(0.95 * n) - 1]
        print(f"\nMCP latency (all queries): median {statistics.median(latencies):.1f}ms, p95 {p95:.1f}ms")
        measured = [g for g in rows if g["prompt_tokens"] is not None]
        print(f"Tokens ({len(measured)}/{n} queries reporting usage): "
              f"prompt={sum(g['prompt_tokens'] for g in measured)} "
              f"completion={sum(g['completion_tokens'] for g in measured)}")


if __name__ == "__main__":
    asyncio.run(main())
