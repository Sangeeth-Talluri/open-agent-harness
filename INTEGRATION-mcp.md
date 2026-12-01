# MCP slice — integration notes

Branch: `feat/mcp` (base `b557423`). This slice landed the MCP client,
the minimal MCP server, the `[mcp]` config section, and
`ToolRegistry::register_external`. The `oah mcp serve` subcommand is
already wired in `src/main.rs` (minimal, self-contained edit) — no
further `main.rs` patch is needed for the server.

## What is done

- `src/tools/mcp.rs` — stdio JSON-RPC 2.0 client (`McpClient`),
  `McpTool` (same `Tool` trait as the built-ins), fail-closed
  discovery, 30s default timeout, stderr passthrough.
- `src/tools/mcp_server.rs` — stdio server for the 7 built-in tools
  via `ToolRegistry` + `DenyGate`.
- `src/config.rs` — `[[mcp.servers]]` (`name`, `command`, `args`,
  `env`, `timeout_secs` default 30).
- `examples/mcp_stub.rs` — in-memory fake server for tests.
- `tests/mcp.rs` — discover / round-trip / gate / broken-server /
  timeout / garbage / server round-trip.

## NOT done (next steps, for the orchestrator)

1. **Wire discovery into `oah run` / `chat`** (`setup()` in
   `src/main.rs`). Suggested shape, per configured server:
   ```rust
   for srv in &cfg.mcp.servers {
       match McpClient::spawn(srv.clone()).await.and_then(|c| async move {
           let tools = c.discover().await?;
           Ok::<_, open_agent_harness::tools::McpError>(tools)
       }).await {
           Ok(tools) => {
               for t in tools { registry.register_external(Box::new(t)); }
               eprintln!("[oah] mcp: registered {} tools from '{}'", n, srv.name);
           }
           Err(e) => eprintln!("[oah] mcp: server '{}' unavailable, skipping: {e}", srv.name),
       }
   }
   ```
   Fail closed per server: a broken server registers zero tools and
   must not fail the whole run — warn and continue. A server whose
   tool name collides with a built-in is shadowed by the built-in
   (`execute` finds the first match); consider warning on that too.
2. **MCP call trace spans** (`src/trace.rs`) — one span per
   `tools/call` (server, tool, latency, error), so MCP calls are
   gradable like built-in calls. Design doc §7.
3. **`oah init`** — write one `[[mcp.servers]]` slot into the
   generated `oah.toml` (design doc §6).
4. **Docs** — `docs/` + README: the `[mcp]` section, the
   `mcp:<server>:<tool>:<args>` gate subject, and the fail-closed
   rule. Update `GAPS.md` with the gap this slice closes.
5. **Non-text content blocks** — `content_blocks_to_output` errors
   honestly on image/resource blocks today. If a server needs them,
   add a renderer per block type (never silently drop content).
6. **Multi-server tool-name collisions** — `McpTool::def().name` is
   the remote tool name verbatim (one server at a time per the
   design doc). If several servers are wired in, consider namespacing
   defs as `<server>:<tool>` and updating the gate-subject tests.
