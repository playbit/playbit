# Little List

Each session has its own task list. The app declares a `docdb` bloblog in
`session` (Shared) and opens it with `SharedDoc::session`. Invitees in that
session share tasks. Little List saves the document and unconfirmed edits in
`session-list.snapshot` in Local-session. You can add or complete tasks
offline, quit, and reopen the same session on this device. When the connection
returns, the app resends pending edits with their original append IDs.

Type a task and press Return to add it. Click its checkbox to mark it done or
undo completion. Task titles support up to 31 KiB of UTF-8 text. Tasks and
their completion state are saved automatically.
The list loads when opened and refreshes on the engine's `DataChanged` events
from AP subscriptions. After reconnecting, the engine pulls missed bloblog entries
and notifies the open list when its data changes.

Run from the repository root:

```sh
./guests/little-list/run.py
```

The script finds `pb` on your PATH or in `target/debug/Playbit.app`. It requires
Python 3, Cargo, and the `wasm32-unknown-unknown` Rust target.

It builds the guest with `pb build` and creates a session on first run. A new
build updates the same session with `pb run --session`. Once the shared log
has been initialized, selecting a new build requires a connection to AP.
The runner opens the saved list with `pb session join` and follows its logs
until you press Ctrl-C. The logs report local edits, changes loaded from
storage, sync waits, failures, and recovery. Task titles stay out of the logs.
If you used the older World-backed runner, it prints the old session ID and
creates a fresh list. Open the old list with `pb session join` in the runner’s profile.
Build output and local app data stay under this guest's `target` directory.

To build the unsigned launcher template, run `python3 published/build.py`
from the guest directory with `pb` on PATH.
The helper remaps the toolchain and source paths before compilation. For a new
publication, sign the resulting private-room package with the designated publisher
in each release environment before publishing it and collecting its admission receipt.
