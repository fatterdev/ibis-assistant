# Shared topology - external SurrealDB + several Ibis clients (WQ-10 T1.4)

This runbook covers the **external-database** topology: one SurrealDB 4.0.0
instance managed outside Ibis, and one or more Ibis runtimes attached to it.
It is the operational half of WQ-10 `T1.1` (`db.mode=remote`, no sidecar) and
`T1.2` (schema-owner lease + minimum-client-version gate). Runtime leases for
the background duties (`T2.1`/`T2.2`) are implemented: with
`runtime.leases.enabled=true` one owner holds each duty, heartbeats renew the
lease and a killed owner is taken over after `lease_secs`. The embedded
default keeps leases off, so a stock install still runs every duty in one
process.

Reference: [WQ-10 runtime topology spec](planning/2026-11-17-wq10-runtime-topology-spec.md)
§3.6/§3.7 and task `T1.4`. The embedded-sidecar runbook stays in
[team_server.md](team_server.md); this document does not replace it.

## 1. Topology

```text
                    +-------------------------------+
   host A  -------- |  SurrealDB 4.0.0 (surrealkv)  | -------- host B
   ibis mcp         |  volume: ibis-shared-db       |          ibis worker
   :3030 /mcp       |  :8000 (loopback or LAN)      |          :3030 /mcp
                    +-------------------------------+
                                  |
                          optional Caddy :8443
                          TLS (local CA) -> wss://
```

- **One database, one namespace/database pair** (`ibis` / `analysis` by
  default). Every client points at the same pair.
- **No sidecar.** With `db.mode=remote` the runtime does not spawn or reconcile
  a SurrealDB child (WQ-10 `T1.1`); the database is an external service.
- **Schema owner.** With `runtime.leases.enabled=true` and
  `runtime.leases.schema_owner=true`, one client takes the schema lease and runs
  `init_schema` + `migrate`; the others verify the version and proceed
  (WQ-10 `T1.2`). A client older than the recorded minimum is refused.
- **Project identity (WQ-10 `T2.3`).** Each `projects[]` entry may carry a
  semantic `key`; the boot resolves it from explicit `key` → `url` →
  `origin` remote → folder name and normalizes remotes to `host/org/repo`.
  Two clones of the same repository share one key; two same-named repositories
  with different remotes stay distinct, and an explicit key claimed by two
  different remotes is refused (the later project is re-keyed to its folder
  name). Existing projects keep the legacy display-name identity; the key is
  additive.
- **Trust boundary.** The Ibis HTTP surface has no authentication; anyone who
  can reach `/mcp` can read team memories and write with any actor. Publish
  `:3030` on a trusted network only, and keep the database port off untrusted
  networks (loopback or the TLS profile).

## 2. Start the external database (compose)

From `deploy/`:

```bash
cp .env.example .env          # set SURREAL_PASS (required, no default)
docker compose -f docker-compose.surrealdb.yml up -d
docker compose -f docker-compose.surrealdb.yml ps
docker compose -f docker-compose.surrealdb.yml logs -f surrealdb
```

The service:

- pins `surrealdb/surrealdb:v4.0.0` (same version as the `surrealdb` crate and
  the CI retrieval-eval job);
- stores the datastore in the named volume `ibis-shared-db` at
  `surrealkv:///data/ibis.db`;
- reads `SURREAL_USER` / `SURREAL_PASS` from the environment (never the
  command line, so `docker inspect` does not leak the password);
- binds `127.0.0.1:8000` by default; set `SURREAL_BIND=0.0.0.0` only behind a
  firewall or the TLS profile;
- health-checks with `surreal is-ready --endpoint ws://127.0.0.1:8000`.

Verify from the host:

```bash
docker compose -f docker-compose.surrealdb.yml exec surrealdb \
  /surreal is-ready --endpoint ws://127.0.0.1:8000
# exit code 0 = ready
```

The namespace and database are created on first write; no manual `DEFINE`
step is needed. The first Ibis client applies the schema (or the schema owner
does, when leases are enabled).

## 3. Attach two Ibis clients

Both clients use the same flat `db_*` keys; `db.mode` selects the external
path. `db_url` is the **WebSocket** endpoint (`/rpc` is required by the
SurrealDB client), not the HTTP root.

**Host A - MCP surface (the client people attach to):**

```json
{
  "db": { "mode": "remote", "required": true },
  "db_url": "ws://db-host:8000/rpc",
  "db_namespace": "ibis",
  "db_database": "analysis",
  "db_user": "root",
  "db_password": "<SURREAL_PASS>",
  "runtime": {
    "role": "mcp",
    "leases": { "enabled": true, "schema_owner": true }
  }
}
```

```bash
ibis serve --team --bind 0.0.0.0
```

**Host B - a second client (worker profile):**

```json
{
  "db": { "mode": "remote", "required": true },
  "db_url": "ws://db-host:8000/rpc",
  "db_namespace": "ibis",
  "db_database": "analysis",
  "db_user": "root",
  "db_password": "<SURREAL_PASS>",
  "runtime": {
    "role": "worker",
    "leases": { "enabled": true, "schema_owner": true }
  }
}
```

```bash
ibis serve --team --bind 0.0.0.0
```

Environment variables work too (`DB_MODE=remote`, `SURREAL_URL`,
`SURREAL_NS`, `SURREAL_DB`, `SURREAL_USER`, `SURREAL_PASS`,
`RUNTIME_ROLE`). The compose file `deploy/docker-compose.yml` exposes the same
switches; it joins the `ibis-shared` network so `ws://surrealdb:8000/rpc`
resolves from inside the team container.

> **Duty ownership (T2.1/T2.2):** with `runtime.leases.enabled=true`, the
> `worker`/`auto` roles acquire one lease per duty (`consolidation`,
> `notifications`, `polling`, `batch`, `indexing`); a second client sees the
> same rows with `held_by_self=false` and does not run them. A killed owner is
> taken over after `lease_secs`; the E16 task `active_key` remains the second
> barrier. With leases off (the embedded default), run **one** worker-capable
> client per store to avoid duplicate loops. The notifier claim in WQ-11
> `T1.4` prevents duplicate digests even without leases.

## 4. TLS in front of SurrealDB (optional)

The database port is loopback-only by default. To expose it to the LAN over
TLS, use the `tls` profile (Caddy, WebSocket pass-through, local CA):

```bash
# .env
SURREAL_TLS_HOST=db.example.lan      # certificate SAN + client host
SURREAL_TLS_BIND=0.0.0.0
SURREAL_TLS_PORT=8443

docker compose -f docker-compose.surrealdb.yml --profile tls up -d
```

Export and trust the CA on every Ibis host:

```bash
docker compose -f docker-compose.surrealdb.yml exec caddy \
  cat /data/caddy/pki/authorities/local/root.crt > ibis-shared-ca.crt

# Linux
sudo cp ibis-shared-ca.crt /usr/local/share/ca-certificates/ibis-shared.crt
sudo update-ca-certificates
# Windows (admin)
certutil -addstore -f Root ibis-shared-ca.crt
# macOS
sudo security add-trusted-cert -d -r trustRoot -k /Library/Keychains/System.keychain ibis-shared-ca.crt
```

Then set `db_url` to `wss://db.example.lan:8443/rpc`. Caddy forwards the
WebSocket upgrade; no extra SurrealDB configuration is needed. For a public
DNS name with a real certificate, replace `tls internal` in
`deploy/Caddyfile.surrealdb` and keep automatic HTTPS enabled (the redirect
listener stays disabled).

> **2026-11-29 drill (Docker 29.9.2, WSL Debian):** pinned
> `surrealdb/surrealdb:v4.0.0` + `caddy:2`; `docker compose --profile tls up -d`
> reached healthy; `curl -k https://localhost:8443/health` -> **200**;
> `curl --cacert ibis-shared-ca.crt ...` -> **200**; a `wss://localhost:8443/rpc`
> client opened with the local CA. Two compose fixes landed:
> the 4.0 image is distroless (no `/bin/sh`), so the healthcheck uses the exec
> form `/surreal is-ready --endpoint http://127.0.0.1:8000`; and the Caddyfile
> uses `auto_https disable_redirects` (not `off`) so the local-CA leaf is
> actually issued.

## 5. Backup / restore drill

Two backup shapes; use both for a production store.

**Logical export (online, portable):**

```bash
docker compose -f docker-compose.surrealdb.yml exec -T surrealdb sh -c '
  /surreal export \
    --endpoint http://127.0.0.1:8000 \
    --user "$SURREAL_USER" --pass "$SURREAL_PASS" \
    --namespace ibis --database analysis \
    /data/ibis-$(date +%F-%H%M).surql
'
docker compose -f docker-compose.surrealdb.yml exec -T surrealdb \
  ls -lh /data/ibis-*.surql
```

> **Use the HTTP endpoint for export/import.** The 4.0 CLI refuses backups over
> the WebSocket protocol on this build (`The protocol or storage engine does
> not support backups on this architecture`); the HTTP endpoint works and the
> server stays online.

The `.surql` file lives on the `ibis-shared-db` volume; copy it off the host
(or write it to a bind mount) as part of the backup job. Restore into a
**fresh** database name first, verify counts, then switch clients:

```bash
docker compose -f docker-compose.surrealdb.yml exec -T surrealdb sh -c '
  /surreal import \
    --endpoint http://127.0.0.1:8000 \
    --user "$SURREAL_USER" --pass "$SURREAL_PASS" \
    --namespace ibis --database analysis_restore \
    /data/ibis-YYYY-MM-DD-HHMM.surql
'
```

Point a throwaway client at `db_database=analysis_restore` and run
`memory_list`/`memory_search` before touching the live database.

**Volume snapshot (cold, byte-exact):**

```bash
docker compose -f docker-compose.surrealdb.yml stop surrealdb
docker run --rm \
  -v ibis-shared_ibis-shared-db:/data:ro \
  -v "$PWD":/backup \
  alpine tar czf /backup/ibis-shared-db.tgz -C /data .
docker compose -f docker-compose.surrealdb.yml start surrealdb
```

Restore: stop the database, extract the archive back into the volume, start.
Never snapshot a live `surrealkv` volume: the files are not guaranteed to be
consistent while the server is writing.

**Drill evidence:** the T1.4 execution ran the same pinned 4.0.0 binary with a
file-backed store (Docker was unavailable on the execution host), exported the
store, imported it into a second database and compared row counts. The exact
commands and results are in
[2026-11-17-wq10-t14-evidence.md](planning/2026-11-17-wq10-t14-evidence.md).

## 6. Upgrade and version skew

Pins: database `v4.0.0`, client crate `surrealdb 4.0.0`, Ibis release `0.2.0`.
The schema owner records the minimum client version (WQ-10 `T1.2`); an older
client is refused instead of writing against a newer schema.

Upgrade order:

1. take a logical export (and a cold volume snapshot if the datastore format
   changes);
2. stop the Ibis clients (drain: `Ctrl-C`/`systemctl stop`, not a kill);
3. upgrade the database image (`docker compose pull surrealdb`, then
   `up -d`) or import the export into a new volume;
4. start one client with `runtime.leases.schema_owner=true`; wait for the
   schema/migration log line;
5. start the remaining clients.

Rollback: keep the previous database image tag and the pre-upgrade export.
For a failed client upgrade, roll the client back first; the minimum-version
gate only refuses clients **older** than the recorded minimum, so a rolled-back
client is refused until the record is lowered (schema-owner action) or the
client is upgraded again.

## 7. Rollback to the embedded sidecar

The external database is opt-in. To return a host to the embedded topology:

1. stop the client;
2. set `db.mode=embedded` (or `DB_MODE=embedded`) and remove `db_url`'s remote
   value / the `SURREAL_*` overrides;
3. start the client: it spawns and reconciles its own sidecar again.

The external volume is untouched; keep it until the embedded store has been
verified, then remove it with
`docker compose -f docker-compose.surrealdb.yml down -v` **only** when its data
is no longer needed.

## 8. T3.2 security/ops closure (2026-11-29)

| Area | Contract | Evidence |
|---|---|---|
| Trust boundary | Credentials are the DB root/user + password; the Ibis HTTP surface has no authentication. Publish `:3030` only on a trusted network; keep the DB port loopback or behind the TLS profile. No ACL/row permissions (WQ-10 §2.3). | §1, §4; `deploy/docker-compose.surrealdb.yml` binds `127.0.0.1` by default |
| Credentials | `SURREAL_PASS` is required (no default); it rides the environment, never the command line; the Settings API masks it. | compose `.env`, `docs/ai_and_settings.md` |
| TLS | Optional Caddy `tls` profile; local CA, `wss://<host>:8443/rpc`; clients trust the CA. The drill above proves termination + CA chain + WSS upgrade. | §4, `deploy/Caddyfile.surrealdb` |
| Backup | Online logical export over HTTP (`/surreal export`), restore into a fresh database and verify; cold volume snapshot only with the DB stopped. | §5; [T1.4 evidence](planning/2026-11-17-wq10-t14-evidence.md) |
| Version skew | DB `v4.0.0`, client crate `surrealdb 4.0.0`; schema owner records `migration:min_client_version`; an older client is refused. Upgrade DB first, then one schema-owner client, then the rest. | §6; [T1.2 evidence](planning/2026-11-17-wq10-t12-evidence.md) |
| Drill | `docker compose --profile tls up -d`, healthcheck healthy, `curl` 200 with and without `-k`, WSS open with the CA. | [T3.2 evidence](planning/2026-11-29-wq10-t32-evidence.md) |

The trust boundary is deliberately **not** an ACL: the database root
credentials and a trusted network are the boundary. A real ACL is a future
requirement, not a v1 default.
