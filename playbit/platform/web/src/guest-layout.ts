// Explicit wasm32 layouts verified against the independent Rust/C compiler fixture.
// Append fields only; retain the published minimum and complete field boundaries.
export interface RecordLayout { minimum: number; size: number; alignment: number; fields: readonly (readonly [number, number])[]; optionalOutputField?: number }
export const ABI = {
    entryHandle: {
        minimum: 32, size: 32, alignment: 8,
        fields: [[0, 4], [4, 4], [8, 8], [16, 15], [31, 1]],
        offsets: { size: 0, written: 4, volume: 8, entry_id: 16, reserved: 31 },
    },
    range: {
        minimum: 16, size: 16, alignment: 4,
        fields: [[0, 4], [4, 4], [8, 4], [12, 4]],
        offsets: { size: 0, written: 4, offset: 8, count: 12 },
    },
    volume: {
        minimum: 80, size: 88, alignment: 8,
        fields: [[0, 4], [4, 4], [8, 8], [16, 16], [32, 4], [36, 4], [40, 4], [44, 4], [48, 4], [52, 4], [56, 8], [64, 16], [80, 4]],
        offsets: { size: 0, written: 4, handle: 8, id: 16, name_offset: 32, name_count: 36, tags_offset: 40, tags_count: 44, rights: 48, flags: 52, file: 56, grant_id: 64, role: 80 },
    },
    volumes: {
        minimum: 64, size: 64, alignment: 8,
        fields: [[0, 4], [4, 4], [8, 8], [16, 4], [20, 4], [24, 4], [28, 4], [32, 4], [36, 4], [40, 4], [44, 4], [48, 4], [52, 4], [56, 4]],
        offsets: { size: 0, written: 4, revision: 8, volumes_data: 16, volumes_capacity: 20, volumes_count: 24, volumes_stride: 28, tags_data: 32, tags_capacity: 36, tags_count: 40, tags_stride: 44, bytes_data: 48, bytes_capacity: 52, bytes_count: 56 },
    },
    capabilities: {
        minimum: 36, size: 36, alignment: 4,
        fields: [[0, 4], [4, 4], [8, 4], [12, 4], [16, 4], [20, 4], [24, 4], [28, 4], [32, 4]],
        offsets: { size: 0, written: 4, names_data: 8, names_capacity: 12, names_count: 16, names_stride: 20, bytes_data: 24, bytes_capacity: 28, bytes_count: 32 },
    },
    argument: {
        minimum: 24, size: 24, alignment: 4,
        fields: [[0, 4], [4, 4], [8, 4], [12, 4], [16, 4], [20, 4]],
        offsets: { size: 0, written: 4, name_offset: 8, name_count: 12, value_offset: 16, value_count: 20 },
    },
    arguments: {
        minimum: 36, size: 36, alignment: 4,
        fields: [[0, 4], [4, 4], [8, 4], [12, 4], [16, 4], [20, 4], [24, 4], [28, 4], [32, 4]],
        offsets: { size: 0, written: 4, arguments_data: 8, arguments_capacity: 12, arguments_count: 16, arguments_stride: 20, bytes_data: 24, bytes_capacity: 28, bytes_count: 32 },
    },
    participant: {
        minimum: 88, size: 344, alignment: 4, optionalOutputField: 88,
        fields: [[0, 4], [4, 4], [8, 16], [24, 16], [40, 16], [56, 32], [88, 256]],
        offsets: { size: 0, written: 4, account_id: 8, device_id: 24, instance_id: 40, build_id: 56, display_name: 88 },
    },
    fileReference: {
        minimum: 32, size: 32, alignment: 8,
        fields: [[0, 4], [4, 4], [8, 8], [16, 15], [31, 1]],
        offsets: { size: 0, written: 4, volume: 8, entry_id: 16, reserved: 31 },
    },
    fileStatus: {
        minimum: 32, size: 32, alignment: 8,
        fields: [[0, 4], [4, 4], [8, 4], [12, 4], [16, 8], [24, 8]],
        offsets: { size: 0, written: 4, kind: 8, flags: 12, file_size: 16, modification_time: 24 },
    },
    fileCloseResult: {
        minimum: 24, size: 24, alignment: 8,
        fields: [[0, 4], [4, 4], [8, 4], [12, 4], [16, 8]],
        offsets: { size: 0, written: 4, error: 8, publication: 12, recovery: 16 },
    },
    fileListEntry: {
        minimum: 28, size: 28, alignment: 4,
        fields: [[0, 4], [4, 4], [8, 4], [12, 4], [16, 4], [20, 4], [24, 4]],
        offsets: { size: 0, written: 4, outcome: 8, kind: 12, name_data: 16, name_capacity: 20, name_count: 24 },
    },
    selection: {
        minimum: 40, size: 40, alignment: 8,
        fields: [[0, 4], [4, 4], [8, 4], [12, 4], [16, 8], [24, 15], [39, 1]],
        offsets: { size: 0, written: 4, present: 8, reserved: 12, volume: 16, entry_id: 24, entry_reserved: 39 },
    },
    event: {
        minimum: 24, size: 32, alignment: 8, optionalOutputField: 24,
        fields: [[0, 4], [4, 4], [8, 8], [16, 4], [20, 4], [24, 4]],
        offsets: { size: 0, written: 4, generation: 8, kind: 16, target: 20, object_id: 24 },
    },
    identity: {
        minimum: 104, size: 360, alignment: 8, optionalOutputField: 104,
        fields: [[0, 4], [4, 4], [8, 8], [16, 16], [32, 16], [48, 16], [64, 32], [96, 4], [100, 4], [104, 256]],
        offsets: { size: 0, written: 4, generation: 8, account_id: 16, device_id: 32, instance_id: 48, session_id: 64, flags: 96, reserved: 100, display_name: 104 },
    },
    app: {
        minimum: 24, size: 24, alignment: 4,
        fields: [[0, 4], [4, 4], [8, 4], [12, 4], [16, 4], [20, 4]],
        offsets: { size: 0, written: 4, init: 8, turn: 12, destroy: 16, user_data: 20 },
    },
    kvQuery: {
        minimum: 56, size: 56, alignment: 4,
        fields: [[0, 4], [4, 4], [8, 4], [12, 32], [44, 4], [48, 4], [52, 4]],
        offsets: { size: 0, written: 4, root_level: 8, root_digest: 12, has_root: 44, limit: 48, reserved: 52 },
    },
    kvRead: {
        minimum: 64, size: 64, alignment: 8,
        fields: [[0, 4], [4, 4], [8, 8], [16, 4], [20, 4], [24, 4], [28, 32], [60, 4]],
        offsets: { size: 0, written: 4, offset: 8, limit: 16, has_root: 20, root_level: 24, root_digest: 28, reserved: 60 },
    },
    bloblogBlob: {
        minimum: 32, size: 32, alignment: 8,
        fields: [[0, 8], [8, 8], [16, 4], [24, 8]],
        offsets: { size: 0, written: 8, data: 16, length: 24 },
    },
    sessionInfo: {
        minimum: 64, size: 64, alignment: 4,
        fields: [[0, 4], [4, 4], [8, 4], [12, 4], [16, 32], [48, 16]],
        offsets: { size: 0, written: 4, flags: 8, reserved: 12, internal_id: 16, key_secret: 48 },
    },
} as const satisfies Record<string, RecordLayout & { offsets: Readonly<Record<string, number>> }>;
