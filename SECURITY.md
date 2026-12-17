# Security policy

## Reporting a vulnerability

Please **do not open a public issue** for a security problem.

Use GitHub's private vulnerability reporting on this repository
(**Security → Report a vulnerability**). Include the affected version, the
platform, reproduction steps and the impact. Do not include real credentials,
customer data or memory content; redact logs.

## Scope

- the `ibis` runtime (Rust) and its MCP surface;
- the Ibis Assistant VS Code extension;
- the team-server container image (`ghcr.io/fatterdev/ibis-assistant/ibis-team`);
- the settings SPA served by the runtime.

## Supported versions

Security fixes target the latest `0.3.x` release. Older pre-release builds are
not supported.

## Handling

We aim to acknowledge a report within 72 hours, agree on a disclosure window,
and ship a fix or mitigation before publishing details. Credit is given on
request.

## Secrets

Ibis keeps provider keys write-only in the settings API and never returns them.
A report that contains a live key should rotate it first.
