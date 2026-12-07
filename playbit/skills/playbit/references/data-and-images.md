# Data and images

Start from Little List’s data operations and event loop. Read the
installed SDK source for signatures instead of guessing from other Rust UI
libraries. `playbit-api` is the guest API; engine/store implementation crates
are not app dependencies.

## Durable records

Volumes contain named entries. Little List keeps its tasks in a docdb document
backed by a bloblog declared under `session` in `playbit-volumes.json`.
Use `SharedDoc::session` to share a document with participants in that session. Its `src/schema.pbdoc-schema` defines the types used
by its Rust bindings. Use `pb schema-gen` after editing that file. For a
key-value store, resolve the entry and use the SDK's KV calls to read and
write binary keys and values.

The volume initializer declares entries to create on first use. To update an
existing entry, write to it through its data API. Persist volume and entry IDs
as needed and resolve current handles after launch or reload. Never
save an `OperationHandle` or `VolumeHandle` as durable state.

## Attach and display an image

Use a file entry in a volume and keep its volume and entry IDs with the item. Keep the
image bytes out of text fields and source code. `pb file-write VOLUME ENTRY PATH`
imports bytes into an existing file entry; it does not create that entry. A
fresh-volume initializer can declare file entries in `blobs` (base58 `id` encoding 15 bytes,
`name`, `bytes`, and optional `mtime`). To prepare a separate image volume, use
the bundled `playbit-mcp` tool's `initialize-root` operation with a fresh volume
ID and a declaration, then explicitly mount that volume. Inspect its `tools/list`
schema first. Do not reinitialize an existing volume to add a file.
These trusted tool operations are distinct from the guest's file APIs.

The SDK declares `begin_file_selection`, but the current native app host returns
`Unsupported`: a declaration is not proof of a working picker. For this
increment, import a test image through the trusted tool workflow, and let the
app select an already mounted volume and resolve a known file name with
`begin_resolve_entry` / `take_resolve_entry`. Label that flow clearly; it is not
a Mac file chooser. Commit the selected file’s volume and entry IDs when the user confirms.

`ViewEncoder::file_image` is explicitly documented as not rendered by shipping
hosts. For this increment, support bounded JPEG attachments: read the volume
file asynchronously with `begin_read_file` / `take_read_file`, then display those
bytes with `ViewEncoder::jpeg_image`. Keep the durable file reference in the
record; the bytes in memory are only a bounded display buffer. Limit attachment
size, concurrent reads and total display memory, show unsupported formats/large
files clearly, and refresh on data changes. Respect host read and scene limits
and include meaningful alternative text. Do not claim arbitrary image formats
or a native file picker are supported.

File-copy declarations also require host support; do not promise them from SDK
signatures alone. A destination would need to be an existing authorized file
entry. Neither selection nor copying grants additional volume authority.

## Cooperative execution

Data operations use begin/take or begin/poll pairs. Retain the admitted handle,
yield, and collect on its matching readiness event. Bound pending operations and
query pages. `WouldBlock` means wait for readiness, not retry on a timer.
Keep rendering/input responsive during import or image loading and expose
failure without reporting missing data as an empty successful result.

For a list with images, demonstrate add/toggle, attach/display, picker cancel,
and reopening with both the list item and attachment retained. Check an existing row
after hot reload. A successful build alone does not establish those behaviors.
