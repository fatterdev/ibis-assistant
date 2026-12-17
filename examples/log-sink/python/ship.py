#!/usr/bin/env python3
"""WQ-11 T3.1 - minimal NDJSON log sink (stdin -> async ingest endpoint).

No third-party dependencies. Retries 409/429/5xx with the same
Idempotency-Key; honours Retry-After (bounded to 30 s). A 4xx other than
408/409/425/429 is permanent and stops the batch.
"""

import argparse
import gzip
import sys
import time
import urllib.error
import urllib.request
import uuid


def ingest_url(base: str) -> str:
    base = base.rstrip("/")
    if base.endswith("/api/v1/logs/ingest") or base.endswith("/api/v1/logs/stream"):
        return base
    return base + "/api/v1/logs/ingest"


def post_batch(args, batch):
    body = "\n".join(batch) + "\n"
    if args.version:
        body = f"INFO ibis-log-sink version={args.version}\n" + body
    data = body.encode("utf-8")
    headers = {
        "X-Ibis-Project": args.project,
        "X-Ibis-Source": args.source,
        "Idempotency-Key": str(uuid.uuid4()),
        "Content-Type": "application/x-ndjson",
        "Accept": "application/json",
    }
    if args.api_key:
        headers["X-API-Key"] = args.api_key
    if not args.no_gzip:
        data = gzip.compress(data)
        headers["Content-Encoding"] = "gzip"

    delay = 0.25
    for attempt in range(args.retries + 1):
        request = urllib.request.Request(
            ingest_url(args.url), data=data, headers=headers, method="POST"
        )
        try:
            with urllib.request.urlopen(request, timeout=args.timeout) as response:
                if 200 <= response.status < 300:
                    return True
                print(f"sink: HTTP {response.status}", file=sys.stderr)
        except urllib.error.HTTPError as error:
            retryable = error.code in (408, 409, 425, 429) or 500 <= error.code < 600
            if not retryable:
                print(f"sink: permanent HTTP {error.code}", file=sys.stderr)
                return False
            retry_after = error.headers.get("Retry-After")
            if retry_after and retry_after.isdigit():
                delay = min(float(retry_after), 30.0)
            print(f"sink: HTTP {error.code}, retry in {delay:.2f}s", file=sys.stderr)
        except OSError as error:
            print(f"sink: transport error: {error}", file=sys.stderr)
        if attempt < args.retries:
            time.sleep(delay)
            delay = min(delay * 2, 5.0)
    return False


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--url", default="http://127.0.0.1:3030")
    parser.add_argument("--api-key", default="")
    parser.add_argument("--project", default="HTTPIngest")
    parser.add_argument("--source", default="stdin.log")
    parser.add_argument("--version", default="")
    parser.add_argument("--batch-size", type=int, default=200)
    parser.add_argument("--timeout", type=float, default=5.0)
    parser.add_argument("--retries", type=int, default=3)
    parser.add_argument("--no-gzip", action="store_true")
    args = parser.parse_args()

    batch = []
    lines = sent = errors = 0
    for raw in sys.stdin:
        line = raw.rstrip("\r\n")
        if not line:
            continue
        lines += 1
        batch.append(line)
        if len(batch) >= args.batch_size:
            if post_batch(args, batch):
                sent += len(batch)
            else:
                errors += 1
            batch = []
    if batch:
        if post_batch(args, batch):
            sent += len(batch)
        else:
            errors += 1
    print(f"logs ship: lines={lines} sent={sent} errors={errors}")
    return 0 if errors == 0 else 1


if __name__ == "__main__":
    raise SystemExit(main())
