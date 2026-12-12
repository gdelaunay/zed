# Zed with ACP extensions

A fork of [Zed](https://github.com/zed-industries/zed) that implements [ACP extensions](https://github.com/gdelaunay/acp-extensions): programs installed once in the client and applied to every ACP agent, in plain ACP, with no protocol change.

https://github.com/user-attachments/assets/819bd367-7733-48d6-ac66-65619e14e333

> [!IMPORTANT]
> This is a prototype to show the model works end to end, built with the help of an AI assistant. It is not an official contribution to Zed.

## What it does

- **Install once, applies to every agent**: Claude, Codex, Gemini or any agent from the ACP registry, with no per-agent configuration.
- **Three levels**, enforced by how Zed wires the extension:
  - `read` gets a copy of the flow;
  - `act` can also send its own messages and answer the agent's questions;
  - `intercept` sits inline and can change, hold or answer any message.
- **Install from a registry**: extensions are listed next to agents in the ACP Registry page, with their level. An extension keeps the level it was installed with: a higher one must be allowed again.
- **Ordering**: intercepting extensions run in the order you choose.
- **Fail-open by default**: an extension that fails or stalls is bypassed, and the thread says so. Set `"on_failure": "close"` to close the connection instead.
- **Zed methods for extensions**: `_zed.dev/list_threads`, `_zed.dev/open_thread` and `_zed.dev/new_thread`, served to extensions only, never to agents.

## Branch

[`acp-extensions/rework`](https://github.com/gdelaunay/zed/tree/acp-extensions/rework) is split into commits, each one a pull request to propose in turn. This README and the default registry are the only fork-specific commits.

## Try it

Build Zed from this branch as usual ([macOS](docs/src/development/macos.md), [Linux](docs/src/development/linux.md), [Windows](docs/src/development/windows.md)), then open the ACP Registry page and switch to Extensions.

The registry comes from the [acp-registry fork](https://github.com/gdelaunay/acp-registry/tree/acp-extensions), set by `acp_registry_url`. A local extension can also be declared by hand:

```json
{
  "acp_extensions": [
    {
      "manifest": "/path/to/acp-extension.json",
      "command": "node",
      "args": ["/path/to/main.js"]
    }
  ]
}
```

## Example extensions

- [acp-companion](https://github.com/gdelaunay/acp-companion) (`intercept`): a sticker and a mood in the reply.
- [acp-trace](https://github.com/gdelaunay/acp-trace) (`read`): session traces to JSONL and OpenTelemetry.
- [acp-shout](https://github.com/gdelaunay/acp-shout) (`intercept`): a minimal one, to try a chain.

## License

Same as Zed. See the [upstream repository](https://github.com/zed-industries/zed).
