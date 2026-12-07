// Pure C app and launcher, linked to the installed Mac SDK with no Rust host wrapper.
#include <playbit/mac.h>

// Observe the scalar handle result while keeping each probe's status export compact.
static PBSysResult probe_handle(PBSysResult result, void* output) {
    if (result < 0) return result;
    if (result == 0) return PB_INTERNAL;
    *(uint64_t*)output = (uint64_t)result;
    return PB_OK;
}
#include <assert.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include "scenes.h"
static const uint8_t checked_key[] = "done";
static const uint8_t declaration[] =
    "{\"permissions\":{\"grants\":[]},\"databases\":[{"
    "\"id\":\"2d7dWtQMvj9WttA3mMnX\",\"name\":\"data\","
    "\"kind\":{\"type\":\"kv_db\"}}],\"blobs\":[]}";

typedef enum Phase { RESOLVE, READ, EDIT, IDLE } Phase;
typedef struct State {
    PBEntryHandle database;
    PBOperationHandle operation;
    Phase phase;
    unsigned initialized, destroyed, checked, dirty, opened;
} State;

static void read_begin(PBContext *ctx, State *s) {
    PBKvRead query = {.size=sizeof(PBKvRead), .limit=1};
    assert(probe_handle(pb_kv_read_begin(ctx, &s->database, checked_key, sizeof(checked_key)-1, &query), &s->operation)==PB_OK);
    s->phase=READ; s->dirty=0;
}

static PBStatus init(PBContext *ctx, void *data, void **output) {
    State *s=data; *output=s; ++s->initialized;
    s->database.size = sizeof(s->database);
    PBVolume volume = {.size=sizeof(PBVolume)}; uint8_t bytes[256];
    PBVolumes volumes = {.size=sizeof(PBVolumes),.volumes_data=&volume,.volumes_capacity=1,.volumes_count=0,.volumes_stride=sizeof(PBVolume),.tags_stride=sizeof(PBRange),.bytes_data=bytes,.bytes_capacity=sizeof(bytes),.bytes_count=0};
    assert(pb_volumes(ctx,&volumes)==PB_OK && volumes.volumes_count==1);
    assert(probe_handle(pb_entry_resolve_begin(ctx,volume.handle,(const uint8_t *)"data",4), &s->operation)==PB_OK);
    s->phase=RESOLVE;
    return PB_OK;
}
static PBStatus turn(PBContext *ctx, void *state) {
    State *s=state;
    for (unsigned n=0;n<256;++n) {
        PBEvent event = {.size=sizeof(PBEvent)}; uint8_t data[64];
        int32_t result=pb_event_poll(ctx,&event,data,sizeof(data));
        if (result==PB_WOULD_BLOCK) break;
        assert(result>=0 && result<=(int32_t)sizeof(data));
        if (event.kind==PB_EVENT_DATA_READY) {
            PBOperationHandle operation;
            assert(result==sizeof(operation) && event.target==0);
            memcpy(&operation,data,sizeof(operation));
            assert(memcmp(&operation,&s->operation,sizeof(operation))==0);
            switch(s->phase) {
                case RESOLVE:
                    assert(pb_entry_resolve_take(ctx, s->operation, &s->database)==PB_OK);
                    read_begin(ctx,s); break;
                case READ: {
                    // KV chunks carry a root (33 bytes), total and offset (8 bytes each).
                    uint8_t chunk[50];
                    uint32_t length=0;
                    PBStatus status=pb_kv_read_take(ctx,s->operation,chunk,sizeof(chunk),&length);
                    if(status==PB_STALE_HANDLE) { read_begin(ctx,s); break; }
                    if(status==PB_NOT_FOUND) s->checked=0;
                    else {
                        assert(status==PB_OK && length==sizeof(chunk) && chunk[49]<=1);
                        s->checked=chunk[49];
                    }
                    s->phase=IDLE; s->opened=1;
                    if(s->dirty) read_begin(ctx,s);
                    break;
                }
                case EDIT:
                    assert(pb_kv_put_take(ctx,s->operation)==PB_OK);
                    read_begin(ctx,s); break;
                case IDLE: assert(0); break;
            }
        } else if (event.kind==PB_EVENT_CLICK && event.target==1 && s->phase==IDLE) {
            const uint8_t value=!s->checked;
            assert(probe_handle(pb_kv_put_begin(ctx, &s->database, checked_key, sizeof(checked_key)-1, &value, sizeof(value)), &s->operation)==PB_OK);
            s->phase=EDIT;
        } else if(event.kind==PB_EVENT_DATA_CHANGED) {
            s->dirty=1;
            if(s->phase==IDLE) read_begin(ctx,s);
        }
    }
    const uint8_t *scene;
    uint32_t length;
    if(!s->opened) { scene=opening; length=sizeof(opening); }
    else if(s->phase==IDLE) { scene=s->checked?on:off; length=s->checked?sizeof(on):sizeof(off); }
    else { scene=s->checked?pending_on:pending_off; length=s->checked?sizeof(pending_on):sizeof(pending_off); }
    return pb_view_submit(ctx,scene,length);
}
static void destroy(void *state) { State *s=state; ++s->destroyed; }
static State state;
static void finished(void) {
    assert(state.initialized==1 && state.destroyed==1);
    puts("C Mac SDK: initialized once, destroyed once before process exit");
}
int main(int argc, char **argv) {
    assert(argc==2);
    PBApp app = {.size=sizeof(PBApp),.init=init,.turn=turn,.destroy=destroy,.user_data=&state};
    // Bad launch arguments must not consume the single main event loop.
    assert(pb_mac_run((const uint8_t *)"relative",8,(const uint8_t *)"C SDK",5,
        declaration,sizeof(declaration)-1,&app)==PB_INVALID_ARGUMENT);
    assert(atexit(finished)==0);
    PBStatus result=pb_mac_run((const uint8_t *)argv[1],(uint32_t)strlen(argv[1]),
        (const uint8_t *)"C SDK",5,declaration,sizeof(declaration)-1,&app);
    fprintf(stderr,"unexpected return from AppKit host: %d\n",result);
    return 1;
}
