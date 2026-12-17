/**
 * Ibis Assistant — OpenCode capture plugin (WQ-12 T0.3).
 *
 * OpenCode has no shell hook config; it exposes the session API to plugins.
 * On `session.idle` this plugin fetches the session messages, serializes the
 * `{info, messages}` document, and pipes it to the one CLI command:
 *
 *   ibis memory capture --harness opencode --transcript - --session-id <id>
 *
 * The transcript reader and all capture/redaction logic stay in Rust. This
 * file only moves the API response to the CLI and never blocks the agent.
 */
export const IbisCapture = async ({ client, directory }) => ({
  event: async ({ event }) => {
    if (event.type !== "session.idle") return;
    const sessionID = event.properties?.sessionID;
    if (!sessionID) return;
    try {
      const result = await client.session.messages({ path: { id: sessionID } });
      const messages = result.data || [];
      const payload = JSON.stringify({
        info: { id: sessionID },
        messages,
      });
      const { spawn } = await import("node:child_process");
      const child = spawn(
        "ibis",
        [
          "memory",
          "capture",
          "--harness",
          "opencode",
          "--transcript",
          "-",
          "--session-id",
          sessionID,
        ],
        { cwd: directory, stdio: ["pipe", "ignore", "ignore"], windowsHide: true },
      );
      child.on("error", () => {});
      child.stdin.on("error", () => {});
      child.stdin.end(payload);
      child.unref();
    } catch {
      // Fail open: capture must never break the agent session.
    }
  },
});
