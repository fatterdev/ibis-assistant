#!/usr/bin/env node
// WQ-11 T3.1 - minimal NDJSON log sink (stdin -> async ingest endpoint).
// Node 18+ (built-in fetch, zlib, crypto). Retries 409/429/5xx with the same
// Idempotency-Key; honours Retry-After (bounded to 30 s).

import { gzipSync } from "node:zlib";
import { randomUUID } from "node:crypto";
import { createInterface } from "node:readline";

const args = new Map();
for (let i = 2; i < process.argv.length; i += 1) {
  const value = process.argv[i];
  if (value === "--no-gzip") args.set("no-gzip", "1");
  else if (value.startsWith("--")) {
    args.set(value.slice(2), process.argv[i + 1] ?? "");
    i += 1;
  }
}

const base = (args.get("url") || "http://127.0.0.1:3030").replace(/\/+$/, "");
const url = base.endsWith("/api/v1/logs/ingest") || base.endsWith("/api/v1/logs/stream")
  ? base
  : `${base}/api/v1/logs/ingest`;
const batchSize = Number(args.get("batch-size") || 200);
const retries = Number(args.get("retries") || 3);
const timeoutMs = Number(args.get("timeout") || 5) * 1000;

async function postBatch(batch) {
  const key = randomUUID();
  let body = batch.join("\n") + "\n";
  if (args.get("version")) body = `INFO ibis-log-sink version=${args.get("version")}\n${body}`;
  let payload = Buffer.from(body, "utf8");
  const headers = {
    "X-Ibis-Project": args.get("project") || "HTTPIngest",
    "X-Ibis-Source": args.get("source") || "stdin.log",
    "Idempotency-Key": key,
    "Content-Type": "application/x-ndjson",
    Accept: "application/json",
  };
  if (args.get("api-key")) headers["X-API-Key"] = args.get("api-key");
  if (!args.get("no-gzip")) {
    payload = gzipSync(payload);
    headers["Content-Encoding"] = "gzip";
  }

  let delay = 250;
  for (let attempt = 0; attempt <= retries; attempt += 1) {
    try {
      const response = await fetch(url, {
        method: "POST",
        headers,
        body: payload,
        signal: AbortSignal.timeout(timeoutMs),
      });
      if (response.ok) return true;
      const retryable =
        [408, 409, 425, 429].includes(response.status) || response.status >= 500;
      if (!retryable) {
        console.error(`sink: permanent HTTP ${response.status}`);
        return false;
      }
      const retryAfter = Number(response.headers.get("retry-after"));
      if (Number.isFinite(retryAfter) && retryAfter > 0) {
        delay = Math.min(retryAfter * 1000, 30_000);
      }
      console.error(`sink: HTTP ${response.status}, retry in ${delay}ms`);
    } catch (error) {
      console.error(`sink: transport error: ${error.message}`);
    }
    if (attempt < retries) {
      await new Promise((resolve) => setTimeout(resolve, delay));
      delay = Math.min(delay * 2, 5000);
    }
  }
  return false;
}

let batch = [];
let lines = 0;
let sent = 0;
let errors = 0;

const reader = createInterface({ input: process.stdin, crlfDelay: Infinity });
for await (const raw of reader) {
  const line = raw.replace(/\r$/, "");
  if (!line) continue;
  lines += 1;
  batch.push(line);
  if (batch.length >= batchSize) {
    if (await postBatch(batch)) sent += batch.length;
    else errors += 1;
    batch = [];
  }
}
if (batch.length) {
  if (await postBatch(batch)) sent += batch.length;
  else errors += 1;
}
console.log(`logs ship: lines=${lines} sent=${sent} errors=${errors}`);
process.exit(errors === 0 ? 0 : 1);
