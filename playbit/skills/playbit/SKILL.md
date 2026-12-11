---
name: playbit
description: Build and modify Playbit apps with a live native GUI and hot reload; explain Playbit volumes, sessions, and synchronization using the installed SDK and tools. Use for Playbit app development and help, not development of the Playbit runtime itself.
---

# Playbit

Playbit apps are living documents backed by independently stored data. Build
against the user's installed Playbit.app. Do not require an implementation
checkout or recreate its runtime in a web page.

## Find the installed capabilities

Resolve this skill's symlink to its real directory in
`Playbit.app/Contents/Resources/skills/playbit`. The matching CLI is
`../../../MacOS/pb` relative to that directory; the Rust SDK is
`../../playbit-api`. Use absolute, quoted paths (app paths can contain spaces).
Use that CLI's `version` and `help` to discover commands. Keep the CLI, engine,
SDK, and GUI from the same installation and use the same `PLAYBIT_PROFILE`.

Read [app development](references/developing-apps.md) when creating or editing
an app, and [data and images](references/data-and-images.md) when adding storage
or images. For a game or anything animated, read
[games and realtime](references/games-and-realtime.md): the canvas frame loop,
input, pixel buffers, sound and the host feature names. For presence and live
messages between instances, read [multiplayer](references/multiplayer.md).
The installed SDK source is the reference for precise Rust signatures:
`../../playbit-api/src/context/` and `../../playbit-api/src/ui/mod.rs`.

For general product context, see [Playbit](https://playbit.app/). The bundled
references work offline. If website guidance differs from the installed tools,
follow the installed capabilities. Report an unavailable capability instead of
inventing an API, command, permission, or substitute architecture.

## Use CLI and MCP together

Use `pb` for scaffolding, building, the retained `pb run` watcher, and GUI
inspection. When the agent has Playbit MCP connected, use its `playbit` tool
for structured session and authorized data operations and `playbit_gui` for
instance-targeted canvas input and rendered screenshots. Discover the installed
tools through `tools/list`. Both interfaces use the same engine and profile.

Check your tool list for `playbit` and `playbit_gui` before choosing. When they
are absent, MCP is not connected: continue with `pb`, which covers the same
work, and tell the user how to connect it. The bundled server is
`../../../MacOS/playbit-mcp` relative to this skill. An MCP client launches it
over stdio with that absolute path as the command and no arguments; set
`PLAYBIT_PROFILE` in its environment only when the CLI uses one. Installing this
skill alone does not connect MCP. Runtime calls start the engine on demand. Keep the MCP process
alive between opening and closing a data context, since contexts belong to that
process. Inspect state before retrying a mutation whose result is uncertain.

## Create, show, then iterate

1. Use the user's chosen source directory. If none is established, ask where
   to keep the app. Keep source outside the app bundle. Run
   `pb init path/to/app --name "App Name"`; it creates missing directories,
   including parents, and requires an empty destination. It supplies a working
   Little List starter with a session-scoped task log and a matching SDK dependency.
   Choose the starter closest to the request with `--template`: `list` (the
   default) for stored data and native controls, `canvas` for a game or other
   pixel canvas with keyboard and pointer input, `multiplayer` for a canvas
   shared live by everyone in a session. The canvas starters have no schema.
   `multiplayer` declares an empty `session` volume so its room can publish
   any user's session. Each starter's `playbit.toml` already lists the host
   features its source uses.
2. Change into the source directory. Immediately run `pb run` in a retained
   terminal/process and let it open the native GUI **before implementing the
   requested changes**. Keep this source
   watcher running while editing. Save the session ID from its JSON output.
3. Inspect the generated `src/app.rs`, `playbit.toml`, and relevant SDK methods.
   Make small usable changes. Successful builds hot-reload the same session;
   failed builds retain the working app and report errors on stderr. App logs
   also stream there. A rebuild follows a saved change to a file's contents.
   Do not start another session for each edit. The exception is
   an update that keeps failing for a reason outside the source, after
   `pb doctor` shows nothing you can fix: then start a new session, and tell the
   user that a new window replaces the old one.
4. Keep persistent data in volumes. Declare shared documents under `session` in `playbit-volumes.json`.
   When the source starts using another host capability, add its name to
   `required_host_features` in `playbit.toml`, in any order.
   For docdb apps, edit `src/schema.pbdoc-schema` in the Schema Editor or
   regenerate Rust bindings after a source edit with `pb schema-gen src/schema.pbdoc-schema`.
5. Exercise the requested behavior in the GUI, including persistence after
   reopening. Inspect the actual window as well as logs/build output. `pb frame`,
   `pb input`, `pb screenshot`, and `pb logs` address the known session instance;
   their command help describes the supported arguments. `pb logs SESSION`
   prints every running instance's log entries; add `--follow` to keep reading,
   `--grep TEXT` to filter and `--json` when you parse the output. A window
   that other windows cover completely stops drawing, so its screenshot goes
   stale; see [verification tools](references/developing-apps.md#verification-tools).

Stopping the watcher retains the session and data. Resume development from the
same source with `pb run --session SESSION`; reopen without source watching with
`pb session join SESSION`, which follows guest logs until the app exits or Ctrl-C
detaches. Add `--detach` to return after launch. Report the source directory,
session, demonstrated behavior, and any unverified limitation. Publishing or sharing is a separate
user intention; creating an app does not require a deployment.

## When something fails

`pb doctor [SESSION]` reports the connection, the result of a synchronization
attempt and the volume it stopped on with its owner and the sessions that use
it, an earlier recorded failure such as a development update, queued
operations, and each session's state on this device. It states what it observed
and repairs nothing. Run it before changing code or restarting anything.

| You see | It means | Do |
| --- | --- | --- |
| `Development update failed: Couldn't sync volume …` | A volume cannot synchronize. An update waits for the live replicas of the volumes its session uses, and for the registration of every volume this account owns. | Run `pb doctor` and read which volume it names, who owns it and which sessions use it. Tell the user; never trash or delete a volume to get past it. Save an edit to retry. |
| `subscribe` or `publish` completes with `Unavailable` | Offline, or the service refused for now. | Run `pb doctor SESSION`. Retry after a delay. |
| `subscribe` or `publish` completes with `AccessDenied` or `Unsupported` | This account cannot open the new session's World or Shared volume on this device, or the session's root volume is not shared with the service. | Do not retry. Read [multiplayer](references/multiplayer.md#readiness-and-errors). |
| `Playbit on this device does not support the host feature …` in the output of `pb run`, `pb join` or `pb logs` | A `required_host_features` name is misspelled, or this device's Playbit lacks it (an older version, or a platform without it). The app did not open. | Copy the names from [games and realtime](references/games-and-realtime.md#host-features). A corrected build does not reopen the app: run `pb stop SESSION`, end `pb run`, then `pb run --session SESSION`. |
| An edit is not picked up | Rebuilds follow file contents, not timestamps. | Save a real change. |

## Data vocabulary

- A **volume** owns named databases/files, permissions, and durable data. Its
  identity is independent of the app that reads it. Store structured records
  other apps can read, rather than hiding reusable data in an opaque app snapshot.
- The **root volume** is the app's configured starting data. A **session** selects
  a build and retains its root identity. Another app can
  use personal data through explicitly selected volumes.
- **Personal** means a non-root personal volume, not the app's private root.
  Prefer one named `personal`; otherwise use the sole personal volume. Inspect
  identities and roles rather than guessing from a label. Ask when multiple
  candidates remain; offer creation when none exists. Finding a volume does not
  grant the app access to it. Request only the necessary read/write access.
- Local writes are durable locally; connected replicas synchronize through
  Playbit. Render local changes without waiting for a server. React to data and
  operation-ready events instead of polling for freshness.

The current Wasm target is `wasm32-unknown-unknown`, with Playbit's syscall
interface, not a browser or WASI environment. Check dependencies against that
target and its available imports. There are no general host-filesystem APIs:
an app cannot open or watch `~/Library/Messages/` yet. Importing a file through
the supported user/tool workflow does not grant arbitrary host-path access.
