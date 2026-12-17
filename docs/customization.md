# Customization

Cocoa supports project instructions, skills and HTTP MCP tools. These guide or extend the agent; none creates a sandbox or grants isolation from your user's files and processes.

## AGENTS.md

Put repository-specific commands, constraints and conventions in `AGENTS.md`. Cocoa loads instructions in this order:

1. Optional global instructions at `~/.config/cocoa/AGENTS.md`.
2. Ancestor `AGENTS.md` files strictly below your home and above the launch directory, broadest first.
3. The launch directory's `AGENTS.md`.

Discovery does not stop at a Git boundary. Outside home, Cocoa loads global and launch-directory instructions only. It does not automatically load `CLAUDE.md` or `AGENTS.override.md`.

Nested rules load as the agent accesses files or runs commands in their directory tree. Shell commands must set `working_directory`; a `cd` inside command text does not load rules. Nested discovery stays inside the original launch directory.

Direct user instructions take precedence, project rules override global rules, and narrower scopes override broader ones. Instructions guide the model; they do not enforce access controls.

Keep each file under 64 KiB and write it as UTF-8 text.

## Skills

Skills package instructions and supporting files for a particular task. Type `$` to browse, or include `$skill-name` as a whitespace-separated reference in a prompt. The agent loads the selected body before working. `/` is reserved for built-in commands.

Create a skill directory containing `SKILL.md` under one of these roots:

| Scope | Roots |
| --- | --- |
| Personal | `~/.agents/skills/`, `~/.config/cocoa/skills/` |
| Project | `.agents/skills/`, `.cocoa/skills/` at the launch directory and ancestors strictly below home |

Outside home, only launch-directory project roots participate. `SKILL.md` requires YAML frontmatter delimited by `---`, a `name`, a `description` and a nonblank Markdown body. Names have 1–64 lowercase ASCII letters/digits with single internal hyphens; descriptions have at most 1024 characters. Files are limited to 64 KiB, with up to 64 discovered skills. Use unique names so a `$` reference identifies one skill.

Put supporting files beside `SKILL.md` and reference them relative to its directory. Restart after adding or renaming skills to refresh completion. Loading a skill does not execute its scripts, install dependencies or add permissions.

## MCP servers

MCP servers expose external tools to root and child agents. Browse curated endpoints and their authentication requirements without connecting:

```sh
cocoa mcp presets
cocoa mcp presets --json
```

Add a preset, use it under another name, or provide a custom URL:

```sh
cocoa mcp add notion
cocoa mcp add work-notion --preset notion
cocoa mcp add docs https://example.com/mcp
```

Replace the example URL with your server. Adding saves the configuration, connects and opens browser OAuth when needed. A failed connection leaves the saved entry for retry. Use `--no-connect` to save without contacting it, or `--no-auth` to connect without browser sign-in. `cocoa mcp auth NAME` authorizes later. `--client-id ID` supplies a pre-registered public OAuth client when dynamic registration is unavailable.

Check each server's region, permissions and authentication requirements before connecting. A preset does not grant account access; some services require vendor approval or authentication Cocoa does not support.

Use `/mcp` for the menu or the [CLI commands](cli.md#mcp-servers) to inspect tools and manage access. Disabling stops new calls while keeping credentials. Logout forgets local OAuth credentials; removal also deletes the configuration. Neither undoes effects or revokes remote consent.

### Header authentication

Use environment references for API-key servers. With `EXA_API_KEY` already exported:

```sh
cocoa mcp add exa https://mcp.exa.ai/mcp --header-env x-api-key=EXA_API_KEY
```

The configuration stores the variable name, not its value. The variable must contain the complete header value, including `Bearer ` where required. Up to eight `Authorization` or `X-*` headers are allowed per server. Header authentication and OAuth client registration cannot be combined. Missing or rejected keys do not trigger anonymous or OAuth fallback; `mcp logout` cannot unset environment variables.

Only connect trusted endpoints; they receive the headers you configure. The agent's shell can still access secrets in files and other processes running as you.

### Runtime HTTP grants

Rust callers can supply session-local endpoints and credentials through `cocoa::mcp::HttpGrant::new(url, headers)` and `McpManager::configure_runtime`. The headers are a `BTreeMap<String, secrecy::SecretString>` with complete values. The same endpoint and header restrictions apply as for configured servers, with at most eight headers and 8192 printable ASCII bytes per value. Values cannot have outer whitespace.

`HttpGrant` cannot be serialized, and its debug output omits headers. Cocoa keeps these credentials out of configuration, history and diagnostics. It sends them only as HTTP headers to the granted endpoint, never through process environment variables or credential files. Empty headers mean unauthenticated HTTP. Rejected credentials never fall back to saved OAuth, and runtime grants cannot start browser authorization. Trust the server with the credentials; its tool results are still returned to the agent.

`configure` replaces only persisted grants and preserves runtime connections, including when session construction reapplies native settings. `configure_runtime` replaces all runtime grants and preserves persisted connections. Both reject duplicate names across sources and enforce a combined sixteen-server limit without changing the registry on failure. Every runtime replacement starts disconnected and permanently invalidates old generated functions, even for identical values. Call `connect` or `connect_all` after replacement. An empty runtime map revokes all runtime grants; already-sent calls may finish. `logout` only disconnects runtime grants and does not erase their headers.

Create a new manager for each unrelated session. Clone a manager only when its owners should share credentials and revocations, such as a root and its child agents. Runtime grants add no credential CLI flags or persistent-secret format.

### Runtime stdio grants and cleanup

Rust session owners can combine `RuntimeGrant::Http(HttpGrant)` and `RuntimeGrant::Stdio(StdioGrant)` with `McpManager::configure_runtime_grants`. The HTTP-only `configure_runtime` API remains available and replaces the same runtime set. Both preserve native grants, reject cross-source collisions and enforce the combined sixteen-server cap atomically.

`StdioGrant::new(executable, arguments, directory, environment)` requires absolute executable and working-directory paths. Cocoa executes that argument vector directly, without a shell or global directory change. The child receives separate stdin/stdout/stderr pipes. Its environment is only `PATH=/usr/bin:/bin`, `LANG=C.UTF-8`, and the explicit `BTreeMap<String, secrecy::SecretString>` overrides. Supply HOME or a different PATH explicitly if needed. Cocoa does not inherit provider credentials or another server's environment. Arguments, paths and environment values are omitted from grant debug output and launch errors. These grants cannot be serialized. Only run trusted executables; a working directory and cleared environment are not a sandbox, and a server can intentionally return its credentials as tool output.

Stdio uses newline-delimited JSON-RPC with an initialization handshake, followed by the same bounded catalogue and generated REPL tools as HTTP. Frames are capped at 1 MiB including the newline, with four admitted requests per manager and four queued frames per connection. Excess stdio requests fail immediately rather than accumulating waiters. Setup has a thirty-second deadline; tool calls use the caller's deadline. Stderr is drained in 4 KiB chunks and discarded, never logged, persisted or returned to the model. Server pings receive a response; unsupported server requests receive `-32601`. Raw protocol errors and server error messages never become diagnostics.

Cancellation or dropping an unfinished stdio call closes that connection and signals its process group. Other calls on that connection fail with unknown effects. No call is replayed or automatically reconnected. Replacing/removing a grant also signals its old process. Connecting a replacement waits for the previous same-name process to settle before launching. Up to sixteen live or retiring subprocess owners are retained per manager; churn cannot create an unbounded cleanup backlog.

`request_shutdown` closes admission and signals all currently granted processes without waiting. `shutdown().await` also joins retired owners and confirms direct-child reaping, pipe closure and process-group disappearance within a shared two-second deadline. On success it retains grants with fresh identities, so the TUI can reuse the manager through an explicit `connect` or `connect_all`. Old generated functions remain revoked. An unconfirmed cleanup leaves admission closed and keeps supervision alive; a later `shutdown` can retry settlement. Dropping the final manager signals cleanup but cannot confirm it. Session construction failures and session closure perform explicit cleanup, including managers still referenced by native UI owners.

Confirmed local cleanup does not prove that a server's network requests, escaped descendants or other external effects stopped. Cancellation/deadline errors and transport failures retain unknown effects. Never retry an ambiguous mutation merely because the transport closed. Session-wide reusable Stop is a separate API.

### Editor MCP grants

`cocoa acp` accepts stdio and HTTP servers in the client's `session/new` request, alongside native configured servers. Names must be unique across both sources, with sixteen servers total. Legacy SSE transport is not supported. HTTP endpoint and header restrictions are the same as the runtime grants above.

Stdio commands must name an absolute executable. Cocoa passes the argument vector directly, runs it in the session directory, and supplies only the baseline environment and that server's explicit variables. It never lends the server the ACP stdin/stdout pipes or inherits Cocoa's provider credentials. Provide explicit PATH or HOME values when the server needs them.

Client credentials stay in memory for the live session. They are not saved into Cocoa configuration, native history, logs or another session's environment. The root and its children share that session's grants. A trusted server can still disclose its own secrets in tool output, so do not use an untrusted endpoint or executable.

Stop retains grants but disconnects transports and revokes generated tool functions. Cocoa reconnects explicitly at the next prompt; old functions remain invalid and no interrupted call is replayed. Unknown remote effects are errors, not confirmation that a mutation stopped. A faulted session cannot be reused. Editor process termination must allow Cocoa to clean up; the [Zed SIGKILL limitation](usage.md#use-cocoa-in-an-editor) also applies to stdio servers.

### Supported servers

Cocoa supports HTTP MCP tools over HTTPS, or plain HTTP on a literal loopback IP. Both stateless and Streamable HTTP servers are supported. Rust session owners can also supply runtime stdio servers on Linux and macOS; there is no stdio CLI or interactive configuration UI. MCP resources and prompts are not supported. Configure at most sixteen servers.

The agent discovers and calls server tools through its [REPL](repl.md#mcp-tools).

## Web search

Built-in Exa search is enabled by default without an account or API key. An explicit search sends the supplied query, not the conversation or provider credentials. Queries can contain text the agent chose from your task, so do not assume they are free of sensitive information. Keyless service access can be rate-limited.

```sh
cocoa search exa
cocoa search disabled
cocoa search mcp exa
```

The MCP option requires an existing enabled server and directs the agent to its native tools instead of `cocoa.web_search`. Adding a server alone does not select it. Selection saves configuration for new sessions without making a network request.

The corresponding `web_search` values are `{"provider":"exa"}`, `{"provider":"disabled"}` and `{"provider":"mcp","server":"exa"}`. A failed MCP search server does not fall back to Exa; select a different provider explicitly. Disabling search does not block shell networking or unrelated MCP tools.
