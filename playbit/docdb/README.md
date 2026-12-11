# docdb
Experimental multiplayer library for Rust.

docdb's API, generated bindings, schemas and stored data are excluded from
Playbit's first-release compatibility promise. They may change incompatibly
without migrations. Use docdb for experiments with disposable or separately
exported data.

The current generator assigns scalar offsets and secondary-object keys from
field declaration order. Reordering, removing or inserting fields can reinterpret
existing data. Before docdb becomes supported, its schema declarations and
generator must preserve permanent field locations and validate additive changes.

## Usage

On macOS, double-click a `.pbdoc-schema` file in Finder to open it in Playbit’s
Schema Editor. Choose **Window → Schema Editor** in Playbit to start a new
schema. Select a type or field to edit it, then save. **Regenerate Source
Bindings** is checked by default when confirming changes and rewrites the
sibling `.rs` file. Schema files contain JSON.
You can rename an existing docdb file from `.json` to `.pbdoc-schema`.

To inspect a DocDB append log on macOS, select it in Playbit's volume browser
and click **Inspect DocDB…** to open the viewer in its own window. Playbit looks for
`src/schema.pbdoc-schema` in the app's registered source folder and opens a file picker if it can't
find the schema. Use **Choose Schema…** to select a different `.json` or
`.pbdoc-schema` file. Playbit replays the history into an in-memory,
read-only document. Browse the schema's root values, table rows, and anonymous
records in the left-hand tree. Click a record ID to open its fields. Table and anonymous types show one column per field.
Drag a header divider to resize its column. Click a header to sort. Use its filter
button to search or filter that column, or right-click the header for the same commands.
Wide reports show fewer records per page. Use the page controls to reach the remaining records. The toolbar
shows the record’s path. Click a breadcrumb to visit an ancestor, or use **Back**
and **Forward** to revisit selections, including the page containing the link. When the
service is unavailable, Playbit labels results reconstructed from the local cache.

The schema generator is also available through `pb`, separate from the dependency-free
document library. From this directory, generate `types.rs` from `types.pbdoc-schema`:

```
pb schema-gen types.pbdoc-schema
```

Pass multiple schema paths to generate several files. Each input must end in `.pbdoc-schema`
and be at most 1 MiB. Generation replaces the sibling `.rs` file and stops with
a nonzero exit status on the first error. It does not require a running engine.

After formatting and changing the imports to `use crate::…`, the output
`types.rs` should match the copy in `src`. Run the library tests with
`cargo test --release --locked`.

## Sequence edits

Sequence offsets exposed to applications count visible bytes. New deletions
record a hide over a half-open interval in physical byte coordinates. An
insertion made at either boundary survives. An insertion made concurrently in
the interior inherits the hide. A new edit made at a visible gap after a hide
uses the position after the hidden bytes. Formatting stays anchored to physical
positions. `Doc::get_ranges` projects its endpoints into `Doc::get_data` and
omits ranges with no visible bytes.

When concurrent transactions format the same byte with the same formatting
key, the larger transaction ID wins on that byte. The lower-ID write still
applies outside the overlap. History can record multiple surviving spans that
share one formatting payload. Replicas exchanging these edits need the updated
merge rule and support for split spans.

Undo lifts the corresponding hide. Overlapping hides continue to mask their
bytes independently. If a conflict suppresses part of an undo transaction,
redo leaves that part suppressed and reapplies the remaining edits.
The application change iterator reports visible insertions,
removals and formatting offsets.

The live byte buffer holds only visible data. Each run of inserted bytes
references its insertion in history, so undo can restore just the newly visible
runs. For bytes that predate the available history, hiding moves their contents
into snapshot fragments and revealing them moves their contents back. Full
snapshots store the visible buffer, physical formatting anchors, hide intervals,
insertion references and any hidden legacy fragments alongside history.

Readers accept earlier snapshots and replay earlier physical removals. Concurrent
legacy removals and new visibility edits on the same object cannot be rebased.
