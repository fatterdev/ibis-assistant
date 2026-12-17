# ibis — agent plugin

Agent Plugins 1.0 per Ibis: skill, hook di sessione, agenti specializzati
e automation templates sopra il runtime MCP Ibis.

## Installazione

Da marketplace (una volta pubblicato `fatterdev/ibis-marketplace`):

```text
vscode://chat-plugin/install?source=fatterdev/ibis-marketplace&plugin=ibis
```

Da sorgente: **Chat: Install Plugin from Source** → URL del repo o cartella locale `plugin/`.
Test locale senza installare: setting `chat.pluginLocations` con `{ "<path>/plugin": true }`.

Raccomandazione per team (nel repo del progetto):

```json
{
  "extraKnownMarketplaces": {
    "ibis": { "source": { "source": "github", "repo": "fatterdev/ibis-marketplace" } }
  },
  "enabledPlugins": { "ibis@ibis": true }
}
```

## Runtime: spawn vs attach

- `plugin/mcp.json` (default): spawn di `ibis -mode stdio -runtime-mode plugin`
  (binario `ibis` sul PATH, plugin data dir isolata).
- Attach a un runtime personale condiviso: sostituire con
  `{ "type": "http", "url": "http://127.0.0.1:3030/mcp" }` — equivalente a esportare
  `IBIS_MCP_URL`. Consigliato quando Cursor/CLI puntano allo stesso daemon.

## Memoria: daemon vs plugin-only

- **Daemon (consigliato):** `ibis run`, `ibis serve --team` o `ibis start` — il
  daemon possiede il loop di consolidamento continuo e la memoria condivisa tra
  IDE. I child si collegano via `IBIS_MCP_URL` o la variante `http` di `mcp.json`.
- **Plugin-only (spawn):** niente loop continuo. Il child pubblica un
  **bridge MCP loopback** (`mcp-bridge-<pid>.json` nella plugin data dir, token
  bearer per processo): `ibis memory session` (recall) e `ibis hook <harness>`
  (capture) lo raggiungono senza daemon, con fallback fail-open. Dopo ogni
  `capture_session_delta` riuscito, se nessun daemon risponde su
  `127.0.0.1:<port>` (default 3030) il child esegue in background **un solo
  pass bounded**: `max_items 5`, timeout 180 s, lease WQ-10 `consolidation` con
  fencing, fail-open. Se il daemon è raggiungibile il child non consolida e
  lascia al daemon l'unica ownership. Opt-out del bridge:
  `IBIS_PLUGIN_BRIDGE=0`.
- Lease trattenuto (daemon o altro child) → nessun pass; lease scaduto →
  takeover con epoch nuovo; lease perso → stop al prossimo item. Un lease
  fallito o trattenuto non interrompe mai la cattura o il plugin.
- Rollback: `ai.consolidation.enabled=false` spegne loop e fallback;
  `memory.capture.mode=off` spegne la cattura. Dettagli: `STATUS.md`.

La cattura è attiva di default (`memory.capture.mode=hybrid`): ogni stop scrive
un digest redatto e bounded via `capture_session_delta`; i segnali scelgono solo
fast-path o coda notturna. Le memorie personali restano `local_only` e non
entrano mai in righe team o prompt cloud.

## Automazioni: cattura e distillazione

`nightly-ingest` (ogni notte alle 03:00) e `weekly-consolidate` (venerdì alle
10:30) sono prompt per l'agente sugli stessi tool MCP. Non sono più
"report-only": catturano, distillano e applicano solo i percorsi sicuri.

- **Auto-apply sicuro:** `memory_consolidate` (dedupe/merge della stessa kind
  alla barra configurata in `ai.consolidation.safe_merge_similarity`, default
  0.90; il loop del daemon resta a `dup_similarity_min` 0.80, decay del rumore,
  nessun hard delete), `memory_promote` per le righe pending che superano già
  la soglia evidenza/confidenza, `memory_review(action=archive)`
  per le righe pending chiaramente rumore.
- **Conferma umana:** sempre per supersede/delete di una memoria team tipizzata
  e per accettare una riga pending sotto soglia. Nessun
  `memory_review(action=accept)` usato come scorciatoia; niente hard delete.
- **Report notturno:** nuove `decision`/`fix`/`rule`/`constraint`/`gotcha`,
  righe proposed/pending, duplicati mergiati, rumore archiviato, salute del
  ticketing.
- **Report settimanale:** kept/updated/deleted per kind, merge applicati
  (vecchio → nuovo), rumore archiviato, e la memoria a più alto impatto ancora
  mancante.
- **Privacy:** le memorie personali restano local-only; nessun contenuto
  personale in righe team, prompt cloud o report. Niente segreti.

Dettagli operativi: [docs/memory_layer.md](../docs/memory_layer.md) e
[docs/ide-integrations.md](../docs/ide-integrations.md).

## Componenti

| Percorso | Ruolo |
|---|---|
| `STATUS.md` | Topologia memoria (daemon vs plugin-only), readiness, data dir |
| `skills/usage` | Contratto di sessione: quando e come usare Ibis (1× `load_session_context`, mappa tool, igiene memoria) |
| `skills/readiness` | Checklist primo uso / finestra vuota con tabella di readiness |
| `skills/status` | Stato backend/AI/ticketing via `settings_get` (+ `ticket_get_capabilities` solo in diagnosi) |
| `skills/remember` | Cattura memoria tipizzata con `memory_add` (7 kind, visibilità team/personal) |
| `skills/set-working-state` | Stato di lavoro corrente via `set_working_state` |
| `skills/ibis-sync-copilot-memory` | Sperimentale: porting delle voci utili da Copilot Memory in `memory_add` tipizzata (sola lettura lato Copilot, provenance nella content) |
| `com.github.copilot/hooks/hooks.json` | `sessionStart` → contratto; `agentStop` → cattura a una riga (`ibis hook copilot`) |
| `com.github.copilot/agents/` | `ibis-forensics` (read-only: why_changed/blast radius/ask), `ibis-curator` (curation memoria) |
| `automations/` | `nightly-ingest` (cron 03:00), `weekly-consolidate` (cron ven 10:30): cattura/distillazione con auto-apply sicuro e report |

## Verifica post-installazione

1. Customizations → Plugins: `ibis` abilitato per l'harness target.
2. MCP server `ibis` avviato (MCP: List Servers) — i server di plugin partono implicitamente fidati.
3. Nuova sessione: `/ibis status` risponde; le skill compaiono in `/` come `/ibis <nome>`; l'hook `sessionStart`
   inietta il contratto (verificare nei log/debug della sessione).

Nota hooks (verificata contro la Copilot hooks reference, docs.github.com/copilot/reference/hooks-reference):
`sessionStart` consuma solo `additionalContext` (contratto iniettato ad avvio/ripresa sessione);
`agentStop` esegue `ibis hook copilot`, che legge `transcriptPath`/`sessionId` dallo stdin,
normalizza il transcript nativo in Rust e chiama `capture_session_delta`. L'hook stampa `{}` e
non blocca mai l'agente; nessuna logica di cattura vive in JS (l'ex `agent-stop.mjs` è rimosso).