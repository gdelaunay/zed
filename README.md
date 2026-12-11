# Zed with ACP extensions

A proof-of-concept fork of [Zed](https://github.com/zed-industries/zed) that implements [ACP extensions](https://github.com/gdelaunay/acp-extensions): programs installed once in the client and applied to every ACP agent, in plain ACP, with no protocol change.

https://github.com/user-attachments/assets/819bd367-7733-48d6-ac66-65619e14e333

> [!NOTE]
> This is a prototype to show the model works end to end. It is not a contribution to Zed and is not meant to be merged as is.

## What it does

- **Install once, applies to every agent**: Claude, Codex, Gemini or any agent from the ACP registry, with no per-agent configuration.
- **Three levels**, enforced by how Zed wires the extension:
  - `read` gets a copy of the flow;
  - `act` can also send its own messages;
  - `intercept` sits inline and can alter or block messages.
- **Install from a registry**: extensions are listed next to agents in the ACP Registry page, with their level.
- **Ordering**: intercepting extensions run in the order you choose.
- **Fail-open by default**: an extension that crashes or stalls is bypassed, and the thread says so. `intercept` extensions can be set to fail closed instead.

## Stages

Each stage is a branch:

1. [`acp-extensions/stage-1`](https://github.com/gdelaunay/zed/tree/acp-extensions/stage-1): `read` and `intercept`, configured in `settings.json`.
2. [`acp-extensions/stage-2`](https://github.com/gdelaunay/zed/tree/acp-extensions/stage-2): `act`, with arbitration of user prompts, plus a few Zed-specific methods for extensions (open or list threads).
3. [`acp-extensions/stage-3`](https://github.com/gdelaunay/zed/tree/acp-extensions/stage-3): registry install, ordering, fail-closed and a settings page.

## Try it

Build Zed from this branch as usual ([macOS](docs/src/development/macos.md), [Linux](docs/src/development/linux.md), [Windows](docs/src/development/windows.md)), then open the ACP Registry page and switch the filter to Extensions.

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
