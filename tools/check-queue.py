"""Exercise concurrent CLI task registration in disposable, logged-out profiles.

Compare binaries with the same build profile. A baseline mismatch is reported
without failing the command. A mismatch in the current binary exits with 1.
"""
import argparse
import json
import os
import subprocess
import tempfile
import threading
from time import perf_counter
from collections import Counter
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path


def exercise(exe, workers):
    # Every executable/round uses a separate temporary home, CLI config, and working directory.
    with tempfile.TemporaryDirectory(prefix="tianyi-queue-") as temp:
        root = Path(temp)
        cfg = root / "config"
        home = root / "home"
        home.mkdir()
        cfg.mkdir()
        env = {key: os.environ[key] for key in ("PATH", "SYSTEMROOT") if key in os.environ}
        for key in ("HOME", "USERPROFILE", "XDG_CONFIG_HOME", "APPDATA", "LOCALAPPDATA",
                    "TMP", "TEMP", "TMPDIR"):
            env[key] = str(home)
        env["RUST_LOG"] = "error"

        def command(*args):
            proc = subprocess.run([exe, "--config-dir", cfg, "-c", "--json", *args],
                                  cwd=root, env=env, stdin=subprocess.DEVNULL,
                                  capture_output=True, timeout=45)
            try:
                output = json.loads(proc.stdout)
            except (ValueError, UnicodeError):
                output = {}
            return proc.returncode, output if isinstance(output, dict) else {}

        barrier = threading.Barrier(workers)
        sources = []
        for n in range(workers):
            source = root / f"offline-{n:02d}.txt"
            source.write_bytes(b"offline" + n * b".")
            sources.append(source)

        def upload(source):
            barrier.wait(timeout=30)
            status, output = command("upload", "--no-wait", "--to", "/", source)
            items = (output.get("data") or {}).get("items", [])
            if status == 0 and output.get("success") is True and len(items) == 1:
                row = items[0]
                task_id = row.get("task_id")
                if (type(task_id) is int and task_id > 0
                        and row.get("queued_only") is True and row.get("status") == "pending"
                        and row.get("name") == source.name
                        and row.get("size") == source.stat().st_size):
                    return status, task_id, None
            # Only report stable categories. Never echo the envelope, paths or raw stderr.
            error = output.get("error")
            code = error.get("code") if isinstance(error, dict) else None
            category = code if code in ("CONFIG", "LOCAL_IO", "CONFLICT") else "OTHER"
            return status, None, category

        started = perf_counter()
        with ThreadPoolExecutor(max_workers=workers) as pool:
            results = list(pool.map(upload, sources))
        elapsed_ms = round((perf_counter() - started) * 1000, 2)
        returned = [i for _, i, _ in results if i is not None]
        disk_json = cfg / "tasks.json"
        try:
            rows = json.loads(disk_json.read_bytes())
            if not isinstance(rows, list):
                raise ValueError
            persisted = sorted(row["id"] for row in rows)
        except (ValueError, OSError, KeyError, TypeError):
            rows, persisted = [], []
        matched = 0
        for source, (_, tid, _) in zip(sources, results):
            if tid is None:
                continue
            matches = sum(
                row.get("id") == tid and row.get("status") == "Pending"
                and row.get("direction") == "Upload" and row.get("file_name") == source.name
                and row.get("file_size") == source.stat().st_size
                and Path(row.get("local_path", "")) == source
                and row.get("bytes_done") == 0 for row in rows
            )
            if matches == 1:
                matched += 1
        query_rc, query = command("tasks")
        data = query.get("data") or {}
        queried = sorted(row["id"] for row in data.get("items", []))
        active = (data.get("counts") or {}).get("active")
        valid_query = (query_rc == 0 and query.get("success") is True
                       and active == len(rows) and queried == persisted)
        valid = (len(returned) == workers and len(set(returned)) == workers
                 and sorted(returned) == persisted and matched == workers and valid_query)
        return {"batch_ms": elapsed_ms,
                "upload_exit_codes": dict(Counter(rc for rc, _, _ in results)),
                "upload_error_codes": dict(Counter(code for _, _, code in results if code)),
                "returned_ids_by_input": [i for _, i, _ in results],
                "unique_ids": len(set(returned)), "persisted_ids": persisted,
                "matched_inputs": matched, "tasks_exit_code": query_rc,
                "tasks_query_matches_disk": valid_query, "active": active, "ok": valid}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--base", type=Path, help="optional earlier tianyi-app executable")
    parser.add_argument("--current", type=Path, required=True, help="tianyi-app executable to verify")
    parser.add_argument("--rounds", type=int, default=5)
    parser.add_argument("--workers", type=int, default=8)
    args = parser.parse_args()
    if not (1 <= args.rounds <= 100 and 1 <= args.workers <= 32):
        parser.error("rounds 1..100 and workers 1..32")
    report = {"workers": args.workers, "rounds": args.rounds}
    for key, binary in (("base", args.base), ("current", args.current)):
        if binary is None:
            continue
        exe = binary.resolve(strict=True)
        measurements = [exercise(exe, args.workers) for _ in range(args.rounds)]
        report[key] = {"exe": str(exe), "measurements": measurements,
                       "passed": sum(result["ok"] for result in measurements)}
    print(json.dumps(report, ensure_ascii=True, indent=2))
    return int(report["current"]["passed"] != args.rounds)


if __name__ == "__main__":
    raise SystemExit(main())
