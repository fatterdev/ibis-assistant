// The guided path through the product: five stops, one next step per page.
// The landing and /features/ read this list; product pages use `next` from
// here so the journey never drifts from the navigation.
export const journey = [
  {
    id: "understand",
    step: 1,
    kicker: "Understand",
    title: "Why project memory matters",
    href: "/",
    body:
      "Chat forgets. The repository does not. Ibis turns git causality, AST structure, logs, and tickets into one graph, then keeps typed memory on that same graph.",
  },
  {
    id: "install",
    step: 2,
    kicker: "Install",
    title: "One binary, one wizard",
    href: "/quickstart/",
    body:
      "Download the runtime from Releases, run the first-launch wizard, and start the personal daemon. No Rust toolchain required.",
  },
  {
    id: "connect",
    step: 3,
    kicker: "Connect",
    title: "Point your MCP client at it",
    href: "/connect/",
    body:
      "VS Code, Cursor, Claude Desktop, or any MCP client: Streamable HTTP at /mcp. Auto, attach, or spawn - pick the runtime shape that fits.",
  },
  {
    id: "use",
    step: 4,
    kicker: "Use",
    title: "Memory, forensics, logs, tickets",
    href: "/features/",
    body:
      "Ask why code changed, analyze a log against the right version, keep a decision, review what the agent learned, and watch it happen live.",
  },
  {
    id: "share",
    step: 5,
    kicker: "Share",
    title: "Put it on your team server",
    href: "/team-server/",
    body:
      "One shared SurrealDB on your own infrastructure. Actor attribution, leases, backup, and TLS - no SaaS, no signup.",
  },
];

/** The next stop for a product page id, or null after the last one. */
export function nextAfter(id) {
  const index = journey.findIndex((stop) => stop.id === id);
  return index >= 0 && index < journey.length - 1 ? journey[index + 1] : null;
}

/**
 * The feature tour order. The five-step path is the spine; these pages are the
 * "Use" stop expanded into one page per capability, with an explicit next.
 */
export const featureJourney = [
  {
    id: "features-memory",
    step: 4,
    kicker: "Typed memory",
    title: "Typed memory",
    href: "/features/memory/",
    body: "Decisions, fixes, rules, constraints, gotchas - reviewed and superseded, not dumped.",
  },
  {
    id: "features-forensics",
    step: 4,
    kicker: "Forensics",
    title: "Forensics",
    href: "/features/forensics/",
    body: "Why did this change, what breaks if I touch it, and what did the code look like at that commit?",
  },
  {
    id: "features-logs",
    step: 4,
    kicker: "Logs",
    title: "Log analysis",
    href: "/features/logs/",
    body: "Static and ast-grep analysis first, AI on the residual, repeats promoted back into rules.",
  },
  {
    id: "features-tickets",
    step: 4,
    kicker: "Tickets",
    title: "Tickets and PRs",
    href: "/features/tickets/",
    body: "Redmine, Jira, and Azure DevOps linked to the commits, files, and changes they describe.",
  },
  {
    id: "features-activity",
    step: 4,
    kicker: "Activity",
    title: "Activity and operations",
    href: "/features/activity/",
    body: "A live, content-free view of what the agents are doing, with review and cancel.",
  },
  {
    id: "features-cli",
    step: 4,
    kicker: "CLI",
    title: "Command line",
    href: "/features/cli/",
    body: "The same graph from the terminal: ingest, ask, analyze, remember, project, doctor.",
  },
];

/** The next feature page after `id`, or the team server after the last one. */
export function nextFeature(id) {
  const index = featureJourney.findIndex((stop) => stop.id === id);
  if (index >= 0 && index < featureJourney.length - 1) return featureJourney[index + 1];
  return journey[journey.length - 1];
}
