# Chidori agents on Floo

A worked example for running a Chidori agent as a long-lived service on
[Floo](https://getfloo.com), the platform agents use to build and run
production web apps: hosting, Postgres, auth, scheduled jobs and storage,
managed through its MCP server and API.

This folder is the Floo counterpart to
[`integrations/cloudflare-durable-objects/`](../cloudflare-durable-objects/).
That integration hosts Chidori's run-store mirror; this one hosts the agent
process itself, using the container recipe from
[`docs/deployment.md`](../../docs/deployment.md) ("A container" and
"Fly.io, Railway, Render: easy-to-provision hosts"), which is the shape Floo
runs.

Chidori's durability model is untouched. The journal still lives in
`.chidori/` next to the agent file, and the deployment rules from the docs
still apply:

1. **One process per agent file.** A run has a single writer, so run exactly
   one Floo service instance for an agent: no replicas, no load balancing.
2. **Keep the process alive.** No scale-to-zero or app sleep: detached-agent
   alarms, signal deliveries, and paused runs need a live server.
3. **Mirror the journal off the machine.** The container filesystem is
   disposable, so set `CHIDORI_RUN_STORE` to an `s3://` mirror (or a
   `chidori cell-store` / Durable Object relay URL). A replacement service
   hydrates any run from the mirror on demand.

## Deploy

Copy this folder's `Dockerfile` and `.env.example` next to your agent, or
point your agent at them from this folder:

```dockerfile
# Dockerfile in this folder: debian + the Chidori install script, then
#   chidori serve agent.ts --host 0.0.0.0 --port 8080
```

Then create and deploy the service through Floo. With an agent connected to
Floo's remote MCP server (`https://api.getfloo.com/mcp`, authorized with
`Authorization: Bearer $FLOO_KEY`; see
https://getfloo.com/docs/guides/mcp), ask it to:

1. Create a Floo app from this folder, building the `Dockerfile`.
2. Set the secrets and environment from `.env.example` (at minimum
   `ANTHROPIC_API_KEY`, `CHIDORI_API_KEY`, `CHIDORI_RUN_STORE`, and the
   mirror's credentials) as Floo secrets/env, not in the image.
3. Deploy it as a single, always-on instance and confirm `GET /health`
   answers on the deployed URL.

The same steps work from the Floo API directly if you are not driving the
deploy through an agent.

## Point clients at it

```bash
export CHIDORI_URL="https://<your-floo-app-url>"
export CHIDORI_API_KEY=<the same key set on the service>
# Drive the agent through the TypeScript or Python SDK, or plain fetch,
# exactly as with any other `chidori serve` deployment.
```

## Configuration

See `.env.example` for the full block. The Floo-specific points are:

- `--host 0.0.0.0` in the `Dockerfile` makes the port reachable outside the
  container; the server then requires `CHIDORI_API_KEY` at startup.
- `CHIDORI_RUN_STORE=s3://...` is what makes the service disposable: without
  a mirror, losing the container loses every journal in `.chidori/`.
- `CHIDORI_DURABILITY=strict` refuses side effects the journal has not
  recorded, matching the production configuration in the deployment docs.

## Notes

- Floo also offers managed Postgres, auth, scheduled jobs, and storage for
  the apps around an agent (dashboards, APIs, webhook receivers). The
  Chidori runtime itself does not need them: its state is the journal and
  the session index, covered above.
