#include <playbit/sys/abi.h>

// Observe the scalar handle result while keeping each probe's status export compact.
static PBSysResult probe_handle(PBSysResult result, void* output) {
    if (result < 0) return result;
    if (result == 0) return PB_INTERNAL;
    *(uint64_t*)output = (uint64_t)result;
    return PB_OK;
}

#include <assert.h>
#include <stddef.h>
#include <stdlib.h>
#include <string.h>

typedef struct Probe {
    const uint8_t *off;
    const uint8_t *on;
    uint32_t off_len, on_len, view_bytes_limit;
    uint32_t initialized, turns, destroyed, submitted;
    int32_t fail_init, fail_turn;
    PBContext *context;
    uint64_t generation;
} Probe;
typedef struct State { Probe *probe; uint32_t checked; } State;

static PBStatus app_init(PBContext *context, void *data, void **output) {
    Probe *probe = data;
    State *state = calloc(1, sizeof(*state));
    if (!state) return PB_UNAVAILABLE;
    state->probe = probe;
    *output = state;
    probe->context = context;
    probe->initialized++;
    assert(pb_host_platform(context) == PB_PLATFORM_MACOS);
    assert(pb_host_platform(NULL) == PB_INVALID_ARGUMENT);
    assert(pb_host_limit(context, PB_LIMIT_VIEW_BYTES) == probe->view_bytes_limit);
    assert(pb_host_limit(context, 0xffffffff) == PB_UNSUPPORTED);
    assert(pb_host_limit(NULL, PB_LIMIT_VIEW_BYTES) == PB_INVALID_ARGUMENT);
    PBIdentity identity = {.size=sizeof(PBIdentity)};
    assert(pb_identity(context, &identity) == PB_OK);
    assert(identity.generation != 0 && identity.flags == 2 && identity.reserved == 0);
    assert(identity.written == sizeof(identity));
    assert(memcmp(identity.display_name, "Zoë", sizeof("Zoë")) == 0);
    const uint32_t identity_prefix = offsetof(PBIdentity, display_name);
    const uint32_t capacities[] = {identity_prefix, 128, sizeof(identity) - 1};
    for (size_t i = 0; i < sizeof(capacities) / sizeof(capacities[0]); i++) {
        identity.size = capacities[i];
        memset(identity.display_name, 0x55, sizeof(identity.display_name));
        assert(pb_identity(context, &identity) == PB_OK);
        assert(identity.size == capacities[i] && identity.written == identity_prefix);
        for (size_t j = 0; j < sizeof(identity.display_name); j++) assert(identity.display_name[j] == 0x55);
    }
    probe->generation = identity.generation;
    const uint8_t invalid_utf8[] = { 0xff };
    assert(pb_log(context, invalid_utf8, 1) == PB_INVALID_ARGUMENT);
    assert(pb_log(context, NULL, 1) == PB_INVALID_ARGUMENT);
    assert(pb_event_poll(context, NULL, NULL, 0) == PB_INVALID_ARGUMENT);
    assert(pb_identity(context, NULL) == PB_INVALID_ARGUMENT);
    assert(pb_identity(context, (PBIdentity *)((uint8_t *)&identity + 1)) == PB_INVALID_ARGUMENT);
    PBEvent untouched = {.size=sizeof(PBEvent),.generation=123,.kind=456,.target=789};
    assert(pb_event_poll(context, &untouched, (uint8_t *)&untouched, 1) == PB_INVALID_ARGUMENT);
    assert(untouched.generation == 123 && untouched.kind == 456 && untouched.target == 789);
    assert(pb_event_poll(context, (PBEvent *)((uint8_t *)&untouched + 1), NULL, 0) == PB_INVALID_ARGUMENT);
    assert(pb_wake_after(context, 0) == PB_INVALID_ARGUMENT);
    assert(pb_update_defer(context, 123) == PB_CONFLICT);
    assert(pb_log(context, (const uint8_t *)"C initialized", 13) == PB_OK);
    return probe->fail_init;
}
static PBStatus app_turn(PBContext *context, void *opaque) {
    State *state = opaque;
    Probe *probe = state->probe;
    probe->turns++;
    if (probe->fail_turn) return probe->fail_turn;
    for (uint32_t count = 0; count < 64; count++) {
        PBEvent event = {.size=sizeof(PBEvent),.generation=123,.kind=456,.target=789};
        int32_t length = pb_event_poll(context, &event, NULL, 0);
        if (length == PB_WOULD_BLOCK) break;
        assert(length >= 0);
        if (length > 0) {
            assert(event.generation == 123 && event.kind == 456 && event.target == 789);
            uint8_t bytes[64];
            assert(length <= (int32_t)sizeof(bytes));
            assert(pb_event_poll(context, &event, bytes, sizeof(bytes)) == length);
            assert(event.kind == PB_EVENT_SUBMIT && length == 4 && memcmp(bytes, "test", 4) == 0);
            probe->submitted++;
        }
        assert(event.generation == probe->generation);
        if (event.kind == PB_EVENT_CLICK) state->checked = !state->checked;
    }
    return pb_view_submit(context, state->checked ? probe->on : probe->off,
        state->checked ? probe->on_len : probe->off_len);
}
static void app_destroy(void *opaque) {
    if (!opaque) return;
    State *state = opaque;
    state->probe->destroyed++;
    free(state);
}
PBApp probe_app(Probe *probe) { return (PBApp){.size=sizeof(PBApp),.init=app_init,.turn=app_turn,.destroy=app_destroy,.user_data=probe}; }
int32_t probe_outside(Probe *probe) {
    assert(pb_host_platform(probe->context) == PB_CONFLICT);
    return pb_log(probe->context, (const uint8_t *)"outside", 7);
}
uint64_t probe_layout(uint32_t index) {
    const uint64_t layout[] = {
        sizeof(PBEvent), _Alignof(PBEvent), offsetof(PBEvent, kind), offsetof(PBEvent, target),
        sizeof(PBIdentity), _Alignof(PBIdentity), offsetof(PBIdentity, flags), offsetof(PBIdentity, reserved),
        sizeof(PBSessionInfo), _Alignof(PBSessionInfo), offsetof(PBSessionInfo, internal_id), offsetof(PBSessionInfo, key_secret),
        sizeof(PBApp), _Alignof(PBApp), offsetof(PBApp, user_data), sizeof(Probe), _Alignof(Probe)
    };
    assert(index < sizeof(layout) / sizeof(layout[0]));
    return layout[index];
}

// Read through the public C contract, including rejected outputs and retry semantics.
PBStatus probe_environment(PBContext *context, uint8_t seed, uint32_t participant_count,
                           uint32_t capability_count, uint32_t expected_deadline_count) {
    PBRange names[32] = {0};
    for (uint32_t i = 0; i < 32; i++) names[i].size = sizeof(PBRange);
    memset(names, 0x55, sizeof(names));
    for (uint32_t i = 0; i < 32; i++) { names[i].size = sizeof(PBRange); names[i].written = 0; }
    uint8_t bytes[1024];
    memset(bytes, 0x55, sizeof(bytes));
    PBCapabilities caps = {.size=sizeof(PBCapabilities),.names_data=names,.names_capacity=0,.names_count=99,.names_stride=sizeof(PBRange),.bytes_data=bytes,.bytes_capacity=sizeof(bytes),.bytes_count=99};
    assert(pb_capabilities(context, &caps) == PB_BUFFER_TOO_SMALL);
    assert(caps.names_count == capability_count && caps.bytes_count > 0);
    assert(names[0].offset == 0x55555555 && bytes[0] == 0x55);
    caps.names_capacity = 32;
    assert(pb_capabilities(context, &caps) == PB_OK);
    assert(caps.names_count == capability_count && names[0].count == 12);
    assert(memcmp(bytes + names[0].offset, "capabilities", 12) == 0);
    assert(names[11].count == 10 && memcmp(bytes + names[11].offset, "host.limit", 10) == 0);
    const char deadline_name[] = "event.poll.deadline";
    uint32_t deadline_count = 0;
    for (uint32_t i = 0; i < caps.names_count; i++) {
        if (names[i].count == sizeof(deadline_name) - 1 &&
            memcmp(bytes + names[i].offset, deadline_name, sizeof(deadline_name) - 1) == 0)
            deadline_count++;
    }
    assert(deadline_count == expected_deadline_count);
    assert(pb_capabilities(context, NULL) == PB_INVALID_ARGUMENT);
    caps.names_data = (PBRange *)&caps;
    assert(pb_capabilities(context, &caps) == PB_INVALID_ARGUMENT);
    caps.names_data = names;
    caps.names_capacity = 257;
    assert(pb_capabilities(context, &caps) == PB_LIMIT_EXCEEDED);

    PBArgument arguments[2] = {0};
    for (uint32_t i = 0; i < 2; i++) arguments[i].size = sizeof(PBArgument);
    memset(arguments, 0x55, sizeof(arguments));
    for (uint32_t i = 0; i < 2; i++) { arguments[i].size = sizeof(PBArgument); arguments[i].written = 0; }
    memset(bytes, 0x55, sizeof(bytes));
    PBArguments args = {.size=sizeof(PBArguments),.arguments_data=arguments,.arguments_capacity=2,.arguments_count=99,.arguments_stride=sizeof(PBArgument),.bytes_data=bytes,.bytes_capacity=0,.bytes_count=99};
    assert(pb_startup_arguments(context, &args) == PB_BUFFER_TOO_SMALL);
    assert(args.arguments_count == 2 && args.bytes_count == 12);
    assert(arguments[0].name_offset == 0x55555555 && bytes[0] == 0x55);
    args.bytes_capacity = sizeof(bytes);
    assert(pb_startup_arguments(context, &args) == PB_OK);
    assert(arguments[0].value_count == 0 && arguments[1].value_count == 3);
    assert(memcmp(bytes + arguments[1].value_offset, "\xe5\xb0\x8f", 3) == 0);
    args.bytes_data = (uint8_t *)arguments;
    assert(pb_startup_arguments(context, &args) == PB_INVALID_ARGUMENT);
    assert(pb_startup_arguments(context, NULL) == PB_INVALID_ARGUMENT);

    PBParticipant people[1] = {0};
    for (uint32_t i = 0; i < 1; i++) people[i].size = sizeof(PBParticipant);
    memset(people, 0x55, sizeof(people));
    for (uint32_t i = 0; i < 1; i++) { people[i].size = sizeof(PBParticipant); people[i].written = 0; }
    uint32_t presence_count = 99;
    assert(pb_presence(context, people, 0, sizeof(PBParticipant), &presence_count) == (participant_count ? PB_BUFFER_TOO_SMALL : PB_OK));
    assert(presence_count == participant_count && people[0].build_id[0] == 0x55);
    assert(pb_presence(context, people, 1, sizeof(PBParticipant), &presence_count) == PB_OK);
    if (participant_count) {
        assert(people[0].account_id[0] == seed + 4);
        assert(people[0].device_id[0] == seed + 1);
        assert(people[0].instance_id[0] == seed + 2);
        assert(people[0].build_id[0] == seed + 3);
        assert(people[0].written == sizeof(PBParticipant));
        assert(memcmp(people[0].display_name, "小", sizeof("小")) == 0);
        const uint32_t prefix = offsetof(PBParticipant, display_name);
        const uint32_t capacities[] = {prefix, 96, sizeof(PBParticipant) - 1};
        for (size_t i = 0; i < sizeof(capacities) / sizeof(capacities[0]); i++) {
            people[0].size = capacities[i];
            uint32_t stride = (capacities[i] + 3) & ~3u;
            memset(people[0].display_name, 0x55, sizeof(people[0].display_name));
            assert(pb_presence(context, people, 1, stride, &presence_count) == PB_OK);
            assert(people[0].size == capacities[i] && people[0].written == prefix);
            for (size_t j = 0; j < sizeof(people[0].display_name); j++) assert(people[0].display_name[j] == 0x55);
        }
    }
    assert(pb_presence(context, people, 1, sizeof(PBParticipant), NULL) == PB_INVALID_ARGUMENT);
    assert(pb_presence(context, people, 1, sizeof(PBParticipant), (uint32_t *)people) == PB_INVALID_ARGUMENT);

    return PB_OK;
}
uint64_t probe_environment_layout(uint32_t index) {
    const uint64_t layout[] = {
        sizeof(PBCapabilities), _Alignof(PBCapabilities), offsetof(PBCapabilities, bytes_data),
        sizeof(PBArgument), _Alignof(PBArgument), offsetof(PBArgument, value_offset),
        sizeof(PBArguments), _Alignof(PBArguments), offsetof(PBArguments, bytes_data),
        sizeof(PBParticipant), _Alignof(PBParticipant), offsetof(PBParticipant, build_id),
        sizeof(PBSurface), _Alignof(PBSurface), offsetof(PBSurface, width),
        offsetof(PBSurface, height), offsetof(PBSurface, pixel_scale), offsetof(PBSurface, inputs),
    };
    assert(index < sizeof(layout) / sizeof(layout[0]));
    return layout[index];
}

// Independent native C consumer: private writes publish only at close.
static PBFileHandle file_open(PBContext *context, PBFileHandle root, uint32_t mode) {
    PBOperationHandle operation;
    PBFileHandle file;
    assert(probe_handle(pb_file_open_begin(context, root, (const uint8_t *)"probe.txt", 9, mode), &operation) == PB_OK);
    assert(probe_handle(pb_file_open_take(context, operation), &file) == PB_OK);
    assert(probe_handle(pb_file_open_take(context, operation), &file) == PB_STALE_HANDLE);
    return file;
}
static void file_close(PBContext *context, PBFileHandle file, uint32_t flags, uint32_t publication) {
    PBOperationHandle operation;
    PBFileCloseResult result = {.size=sizeof(PBFileCloseResult)};
    assert(probe_handle(pb_file_close_begin(context, file, flags), &operation) == PB_OK);
    assert(pb_file_close_take(context, operation, &result) == PB_OK);
    assert(result.error == 0 && result.publication == publication && result.recovery == 0);
}
PBStatus probe_file_calls(PBContext *context, PBFileHandle root) {
    const uint8_t content[] = {1, 2, 3, 4, 5};
    PBOperationHandle operation;
    PBFileHandle writer = file_open(context, root, PB_FILE_WRITE);
    assert(probe_handle(pb_file_write_begin(context, writer, 0, content, sizeof(content)), &operation) == PB_OK);
    assert(pb_file_write_take(context, operation) == PB_OK);
    assert(pb_file_write_take(context, operation) == PB_STALE_HANDLE);
    assert(probe_handle(pb_file_read_begin(context, writer, 0, 5), &operation) == PB_INVALID_ARGUMENT);
    assert(probe_handle(pb_file_write_begin(context, writer, 0, NULL, 5), &operation) == PB_INVALID_ARGUMENT);
    assert(probe_handle(pb_file_write_begin(context, writer, 0, content, 1048577), &operation) == PB_LIMIT_EXCEEDED);
    file_close(context, writer, 0, PB_FILE_PUBLISHED);
    assert(probe_handle(pb_file_write_begin(context, writer, 0, content, 5), &operation) == PB_STALE_HANDLE);
    PBFileHandle reader = file_open(context, root, PB_FILE_READ);
    uint8_t storage[8]; memset(storage, 0x55, sizeof(storage));
    uint32_t byte_count = 77;
    assert(probe_handle(pb_file_read_begin(context, reader, 0, 5), &operation) == PB_OK);
    assert(pb_file_read_take(context, operation, storage, 2, &byte_count) == PB_BUFFER_TOO_SMALL);
    assert(byte_count == 5 && storage[0] == 0x55);
    assert(pb_file_read_take(context, operation, (uint8_t *)&byte_count, sizeof(storage), &byte_count) == PB_INVALID_ARGUMENT);
    assert(pb_file_read_take(context, operation, storage, sizeof(storage), NULL) == PB_INVALID_ARGUMENT);
    assert(pb_file_read_take(context, operation, storage, sizeof(storage), &byte_count) == PB_OK);
    assert(byte_count == 5 && memcmp(storage, content, 5) == 0);
    assert(pb_file_read_take(context, operation, storage, sizeof(storage), &byte_count) == PB_STALE_HANDLE);
    assert(probe_handle(pb_file_read_begin(context, reader, 3, 5), &operation) == PB_OK);
    assert(pb_file_read_take(context, operation, storage, sizeof(storage), &byte_count) == PB_OK);
    assert(byte_count == 2 && storage[0] == 4 && storage[1] == 5);
    assert(probe_handle(pb_file_read_begin(context, reader, 6, 5), &operation) == PB_OK);
    assert(pb_file_read_take(context, operation, storage, sizeof(storage), &byte_count) == PB_OK && byte_count == 0);
    assert(probe_handle(pb_file_read_begin(context, reader, 0, 0), &operation) == PB_OK);
    assert(pb_file_read_take(context, operation, storage, sizeof(storage), &byte_count) == PB_OK && byte_count == 0);
    assert(probe_handle(pb_file_read_begin(context, reader, UINT64_MAX, 5), &operation) == PB_LIMIT_EXCEEDED);
    assert(probe_handle(pb_file_read_begin(context, reader, 0, 65537), &operation) == PB_LIMIT_EXCEEDED);
    PBFileHandle stale = reader; stale++;
    assert(probe_handle(pb_file_read_begin(context, stale, 0, 5), &operation) == PB_STALE_HANDLE);
    assert(probe_handle(pb_file_write_begin(context, reader, 0, content, 5), &operation) == PB_INVALID_ARGUMENT);
    assert(probe_handle(pb_file_status_begin(context, reader), &operation) == PB_OK);
    PBFileStatus status = {.size=sizeof(PBFileStatus)};
    assert(pb_file_status_take(context, operation, &status) == PB_OK);
    assert(status.kind == PB_FILE_KIND_FILE && status.file_size == 5 && (status.flags & PB_FILE_SIZE_VALID));
    file_close(context, reader, 0, PB_FILE_NOT_PUBLISHED);
    writer = file_open(context, root, PB_FILE_WRITE);
    assert(probe_handle(pb_file_write_begin(context, writer, 0, NULL, 0), &operation) == PB_OK);
    assert(pb_file_write_take(context, operation) == PB_OK);
    file_close(context, writer, PB_FILE_CLOSE_DISCARD, PB_FILE_NOT_PUBLISHED);
    return PB_OK;
}
PBStatus probe_persistent_file_begin(PBContext *context, PBFileHandle file,
    const uint8_t *bytes, uint32_t length, PBOperationHandle *output) {
    return probe_handle(pb_file_write_begin(context, file, 0, bytes, length), output);
}
PBStatus probe_persistent_file_take(PBContext *context, PBOperationHandle handle) {
    return pb_file_write_take(context, handle);
}
uint64_t probe_file_layout(uint32_t index) {
    const uint64_t layout[] = {
        sizeof(PBFileHandle), _Alignof(PBFileHandle), sizeof(uint32_t),
        sizeof(PBFileStatus), _Alignof(PBFileStatus), offsetof(PBFileStatus, modification_time),
        sizeof(PBFileCloseResult), _Alignof(PBFileCloseResult), offsetof(PBFileCloseResult, recovery),
        sizeof(PBFileListEntry), _Alignof(PBFileListEntry), offsetof(PBFileListEntry, name_data),
    };
    assert(index < sizeof(layout) / sizeof(layout[0]));
    return layout[index];
}
