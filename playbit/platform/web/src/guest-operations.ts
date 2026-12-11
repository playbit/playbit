import { MAX_TEXT_EVENT_BYTES } from "./text-input.ts";
import { MAX_VIEW_BYTES } from "./scene.ts";
import { ABI as L } from './guest-layout.ts';
import { ChannelHost } from "./channel-host.ts";
import type { ChannelExports } from "./channel-host.ts";
import type { GuestOperations } from "./guest-imports.ts";
import { supportsDeadline } from "./guest-imports.ts";
import { clockNs, INDEFINITE } from "./guest-deadline.ts";
import { AbiError, Input, Output, admit, bytes, captureResult, disjoint, view, record, recordArray, publishRecord } from "./guest-memory.ts";
import type { BufferLayout, ResultSnapshot } from "./guest-memory.ts";
import { fileOperations } from "./file-operations.ts";
import type { FileCompletion, OwnedFileHost } from "./file-operations.ts";
import type { FileBackend } from "./file-backend.ts";
import { GuestData } from "./guest-data.ts";
import type { GuestWork, QueuedEvent } from "./guest-work.ts";
export interface GuestHost extends OwnedFileHost, ChannelExports {
    memory: WebAssembly.Memory;
    pb_input(length: number): number;
    pb_output(): number;
    pb_web_result(): number;
    pb_web_volumes(): number;
    pb_web_volumes_acquire(revision: bigint): number;
    pb_web_file_dispose(generation: number, slot: number): number;
    pb_web_capabilities(): number;
    pb_web_host_limit(limit: number): number;
    pb_web_entry_resolve(generation: bigint, slot: number, name: number, length: number): number;
    pb_web_volume_authorize(generation: bigint, slot: number, rights: number): number;
    pb_web_volume_check(generation: bigint, slot: number, rights: number): number;
    pb_web_entry_authorize(entry: number): number;
    pb_web_kv_keys(entry: number, query: number, after: number, length: number): number;
    pb_web_kv_read(entry: number, key: number, length: number, query: number): number;
    pb_web_kv_put(entry: number, key: number, length: number, value: number, valueLength: number): number;
    pb_web_kv_delete(entry: number, key: number, length: number): number;
    pb_web_bloblog_append(entry: number, blobs: number, count: number, stride: number, appendId: number): number;
    pb_web_bloblog_read(entry: number, cursor: number, length: number, offset: bigint): number;
}
export interface GuestIdentity {
    account: Uint8Array;
    device: Uint8Array;
    instance: Uint8Array;
    session: Uint8Array;
    displayName: string;
}
interface Services {
    appendLog?(prepared: Uint8Array<ArrayBuffer>, appendId: Uint8Array<ArrayBuffer>, submitted: () => void, signal?: AbortSignal): Promise<void>;
    readLog?(entry: Uint8Array<ArrayBuffer>, read: () => Promise<Uint8Array<ArrayBuffer>>): Promise<Uint8Array<ArrayBuffer>>;
    channels?(): import("./session-channels.ts").SessionChannels;
    identity?(): GuestIdentity | undefined;
    sessionKeySecret?(): ArrayLike<number> | undefined;
    memory(): WebAssembly.Memory;
    host(): GuestHost;
    events: QueuedEvent[];
    work: GuestWork;
    log(text: string): void;
    wouldBlock?(): void;
    waitForEvent?(deadline: bigint): Promise<void>;
    submit(scene: Uint8Array<ArrayBuffer>): void;
    ready?(): void;
    revision?(): string;
    execute?<T>(callback: () => T): Promise<T>;
    files?(): FileBackend;
    fileFailure?(error: unknown): void;
    admitOperation?(opcode: number): number;
}
const encoder = new TextEncoder(), decoder = new TextDecoder("utf-8", { fatal: true });
interface Retained { bytes?: Uint8Array<ArrayBuffer>; entry?: Uint8Array<ArrayBuffer>; owned?: FileCompletion }
export const IDENTITY_CHANGED = 0x80000015;
type EnvironmentChange = 5 | typeof IDENTITY_CHANGED;
export type RuntimeOperations = GuestOperations & { data: GuestData<Retained>; reset(): void; refreshVolumes(): void; environmentChanged(kind: EnvironmentChange): void; readonly quitOnLastWindow: boolean; readonly wakeDue: boolean; queueWake(): void; cancelWake(): void; channelEvent(name:string,source:Uint8Array,message:Uint8Array,data:Uint8Array):boolean };
// Private capability ceiling. The host evaluates Write against the specific KV entry.
const KV_WRITE = 8;
const volumesLayout: readonly BufferLayout[] = [[16, L.volume, 256], [32, L.range, 16384], [48, null, 1048576]];
// Mirrors the SDK's minimum and maximum guest wake delays, in milliseconds.
const MIN_WAKE_DELAY = 1000, MAX_WAKE_DELAY = 86_400_000;
export function guestOperations(services: Services): RuntimeOperations {
    let quitOnLastWindow: boolean | undefined;
    let wake: { due: bigint; timer?: ReturnType<typeof setTimeout> } | undefined;
    function cancelWake(): void {
        clearTimeout(wake?.timer);
        wake = undefined;
        services.work.cancelWake();
    }
    function queueWake(): void {
        if (!wake || clockNs() < wake.due || services.work.draining) return;
        try { services.work.queue({ kind: 10, target: 0, data: new Uint8Array() }); }
        catch (error) {
            // A full event queue leaves the expired deadline pending until an
            // existing event has drained. A wake never displaces an input.
            if (error instanceof AbiError && error.status === -9) return;
            throw error;
        }
        clearTimeout(wake.timer);
        wake = undefined;
    }
    const channelHost=new ChannelHost(()=>services.host());
    const session=()=>{const client=services.channels?.();if(!client)throw new AbiError(-7);return client;};
    let volumeWatch: bigint | undefined;
    const environmentChanges = new Set<EnvironmentChange>();
    let volumes: { status: number; snapshot?: ResultSnapshot } | undefined;
    const pending = new GuestData<Retained>(services.work, () => services.ready?.(), () => services.revision?.() ?? "");
    const execute = <T>(callback: () => T): Promise<T> => services.execute ? services.execute(callback) : Promise.resolve().then(callback);
    const authority = () => services.admitOperation?.(0x7) ?? 0;
    function volumeRevision(): bigint | undefined {
        const prefix = volumes?.snapshot?.prefix;
        return prefix && new DataView(prefix.buffer, prefix.byteOffset, prefix.byteLength).getBigUint64(8, true);
    }
    function queueVolumeChange(): void {
        const revision = volumeRevision();
        if (volumeWatch === undefined || revision === undefined || volumeWatch >= revision || services.work.draining) return;
        const data = new Uint8Array(8);
        new DataView(data.buffer).setBigUint64(0, revision, true);
        try { services.work.queue({ kind: 17, target: 0, data }); }
        catch (error) { if (error instanceof AbiError && error.status === -9) return; throw error; }
        volumeWatch = undefined;
        services.ready?.();
    }
    function flushEnvironmentChanges(): void {
        for (const kind of environmentChanges) {
            if (!services.events.some(event => event.kind === kind)) {
                try { services.work.queue({ kind, target: 0, data: new Uint8Array() }); }
                catch (error) { if (error instanceof AbiError && error.status === -9) return; throw error; }
                services.ready?.();
            }
            environmentChanges.delete(kind);
        }
    }
    function begin(kind: number, credit: number, run: (submitted: () => void, signal?: AbortSignal) => Promise<{ status: number; value?: Retained }>, authorize: () => number): bigint {
        return pending.begin(kind, credit + 256, run, () => authority() || authorize(), undefined, kind === 16 || kind === 14);
    }
    function mount(generation: bigint, slot: number, rights: number): () => number {
        const check = () => authority() || services.host().pb_web_volume_check(generation, slot, rights);
        const status = check();
        if (status) throw new AbiError(status);
        return check;
    }
    function fileMount(reference: Uint8Array<ArrayBuffer>, rights: number): () => number {
        const record = new DataView(reference.buffer);
        const current = mount(BigInt(record.getUint32(12, true)), record.getUint32(8, true), rights);
        return () => {
            const status = current();
            if (status || rights !== 1) return status;
            const host = services.host(), input = host.pb_input(40);
            if (!input) return -9;
            const bytes = new Uint8Array(host.memory.buffer, input, 40);
            bytes.fill(0); bytes.set(reference, 8);
            return host.pb_web_entry_authorize(8);
        };
    }
    function catalogMount(generation: bigint, slot: number): () => number {
        const current = mount(generation, slot, 1);
        return () => current() || services.host().pb_web_volume_authorize(generation, slot, 1);
    }
    function hostCall(source: Uint8Array<ArrayBuffer>, operation: (host: GuestHost) => number, result: (host: GuestHost) => Retained): Promise<{ status: number; value?: Retained }> {
        return execute(() => {
            const host = services.host(), pointer = host.pb_input(source.length);
            if (!pointer) return { status: -9 };
            new Uint8Array(host.memory.buffer, pointer, source.length).set(source);
            const status = operation(host);
            return { status, value: status ? undefined : result(host) };
        });
    }

    function bytesResult(host: GuestHost, length: number, maximum: number): Retained {
        if (length < 0 || length > maximum) throw new AbiError(-9);
        const region = admit(host.memory, host.pb_output(), length, 1, 1, maximum);
        return { bytes: bytes(host.memory, region).slice() };
    }
    function bytesTake(generation: bigint, slot: number, kind: number, pointer: number, capacity: number | bigint, count: number, limit: number): number | bigint {
        pending.admit(generation, slot, kind);
        const width = typeof capacity === "bigint" ? 8 : 4;
        const memory = services.memory(), header = admit(memory, count, 1, width, width, 1);
        if (typeof capacity === "bigint" && (capacity < 0n || capacity > 0xffffffffn)) throw new AbiError(-9);
        const output = admit(memory, pointer, Number(capacity), 1, 1, limit); disjoint([header, output]);
        return pending.take(generation, slot, kind, value => {
            const frame = value.bytes!;
            if (width === 8) view(memory, header).setBigUint64(0, BigInt(frame.length), true);
            else view(memory, header).setUint32(0, frame.length, true);
            if (frame.length > output.length) return -11;
            bytes(memory, output).set(frame); return 0;
        });
    }
    function bloblogAppend(generation: bigint, slot: number, log: number, blobs: number, count64: bigint, stride: bigint, appendId: number) {
        return call(() => {
            if (count64 < 0n || count64 > 65535n) throw new AbiError(-9);
            const count = Number(count64);
            if (!appendId) throw new AbiError(-3);
            if (stride < 0n || stride > 4096n) throw new AbiError(-9);
            const memory = services.memory();
            const width = L.bloblogBlob.size;
            const overhead = 140 + count * (59 - width);
            const budget = Math.floor((pending.work.availableBytes() - 256 - overhead) / 2);
            const input = new Input(memory, [], budget), entryOffset = input.entryFromId(generation, slot, log);
            const idOffset = input.id(appendId), blobsOffset = input.blobs(blobs, count, Number(stride)), source = input.finish();
            const entry = source.slice(entryOffset, entryOffset + 32);
            let length = 0;
            return begin(13, 2 * source.length + overhead, async (submitted, signal) => {
                if (!services.appendLog) return { status: -5 };
                const prepared = await hostCall(source,
                    host => { length = host.pb_web_bloblog_append(entryOffset, blobsOffset, count, width, idOffset); return length < 0 ? length : 0; },
                    host => bytesResult(host, length, 136 + source.length + 4 + count * 59));
                if (prepared.status) return prepared;
                const bytes = prepared.value!.bytes!;
                await services.appendLog(bytes, source.slice(idOffset, idOffset + 16), submitted, signal);
                return { status: 0, value: { bytes: bytes.slice(32, 32 + bytes[31]!) } };
            }, fileMount(entry, 2));
        });
    }
    function bloblogRead(generation: bigint, slot: number, log: number, cursor: number, length: bigint, offset: bigint) {
        return call(() => {
            if (offset < 0n || offset > 0xffffffffn || (length === 0n && offset !== 0n)) throw new AbiError(-3);
            const memory = services.memory();
            const input = new Input(memory), entryOffset = input.entryFromId(generation, slot, log);
            if (length < 0n || length > 104n) throw new AbiError(-9);
            const cursorOffset = input.text(cursor, Number(length), 104), source = input.finish();
            let count = 0;
            const entry = source.slice(entryOffset, entryOffset + 32);
            return begin(14, 2 * source.length, async () => {
                if (!services.readLog) return { status: -5 };
                const read = async () => {
                    const result = await hostCall(source,
                        host => { count = host.pb_web_bloblog_read(entryOffset, cursorOffset, Number(length), offset); return count < 0 ? count : 0; },
                        host => bytesResult(host, count, host.memory.buffer.byteLength));
                    if (result.status) throw new AbiError(result.status);
                    return result.value!.bytes!;
                };
                const page = await services.readLog(entry, read);
                return { status: 0, value: { bytes: page } };
            }, fileMount(entry, 1));
        });
    }
    function call(operation: () => number | bigint | Promise<number | bigint>): number | bigint | Promise<number | bigint> {
        try {
            const result = operation();
            const done = (status: number | bigint) => { if (status === -6) services.wouldBlock?.(); return status; };
            return typeof result === 'number' || typeof result === 'bigint' ? done(result) : result.then(done);
        }
        catch (error) {
            if (error instanceof AbiError) {
                if (error.status === -6) services.wouldBlock?.();
                return error.status;
            }
            // Runtime/engine traps must reach enterGuest, which halts this instance.
            throw error;
        }
    }
    function pollEvent(pointer: number, payload: number, capacity: number): number {
        try {
            const memory = services.memory(), header = record(memory, pointer, L.event);
            const output = admit(memory, payload, capacity, 1, 1, MAX_TEXT_EVENT_BYTES);
            disjoint([header, output]);
            view(memory, header).setUint32(L.event.offsets.written, 0, true);
            queueWake();
            const event = services.events[0]; if (!event) return -6;
            if (event.data.length > output.length) return event.data.length;
            bytes(memory, output).set(event.data);
            const data = new Uint8Array(L.event.size), result = new DataView(data.buffer);
            result.setBigUint64(8, services.work.epoch, true); result.setUint32(16, event.kind, true); result.setUint32(20, event.target, true);
            result.setUint32(L.event.offsets.object_id, event.objectId ?? 0, true);
            publishRecord(memory, header, L.event, data);
            services.work.poll(); if(event.kind===18)session().consumed(event.data.length,event.data.slice(8,88),event.data.slice(88,104));
            if (!services.work.draining) flushEnvironmentChanges();
            queueVolumeChange(); return event.data.length;
        } catch (error) {
            if (error instanceof AbiError) return error.status; throw error;
        }
    }
    function pollDeadline(pointer: number, payload: number, capacity: number, deadline: bigint): number | Promise<number> {
        const poll = () => {
            const result = pollEvent(pointer, payload, capacity);
            if (result !== -6) return result;
            if (services.work.draining) return -10;
            if (deadline !== INDEFINITE && deadline <= clockNs()) return -6;
        };
        const initial = poll();
        if (initial !== undefined) return initial;
        return (async () => {
            for (;;) {
                await services.waitForEvent!(deadline);
                // Re-admit both caller-owned spans on the resumed Wasm turn.
                const result = poll();
                if (result !== undefined) return result;
            }
        })();
    }
    return {
        admitOperation: services.admitOperation,
        data: pending,
        cancelWake,
        queueWake,
        get wakeDue() { return wake !== undefined && clockNs() >= wake.due; },
        pb_wake_after: delay => call(() => {
            if (services.work.draining) return -10;
            if (!Number.isInteger(delay) || delay < MIN_WAKE_DELAY || delay > MAX_WAKE_DELAY) return -3;
            cancelWake();
            const alarm: NonNullable<typeof wake> = { due: clockNs() + BigInt(delay) * 1_000_000n };
            wake = alarm;
            const arm = () => {
                if (wake !== alarm) return;
                const remaining = alarm.due - clockNs();
                if (remaining <= 0n) { services.ready?.(); return; }
                alarm.timer = setTimeout(arm, Number((remaining + 999_999n) / 1_000_000n));
            };
            arm();
            return 0;
        }),
        environmentChanged(kind) {
            if (services.work.draining) return;
            environmentChanges.add(kind);
            flushEnvironmentChanges();
        },
        channelEvent(name,source,message,data){
            const handle=channelHost.find(name);if(!handle.length)return false;
            const payload=new Uint8Array(104+data.length);payload.set(handle,0);payload.set(source,8);payload.set(message,88);payload.set(data,104);services.work.queue({kind:18,target:0,data:payload});services.ready?.();return true;
        },
        reset: () => {
            // Clear owner declarations only after accepted work has drained.
            cancelWake();
            pending.reset();
            quitOnLastWindow = undefined;
            volumes = undefined;
            volumeWatch = undefined;
            environmentChanges.clear();
        },
        get quitOnLastWindow() { return quitOnLastWindow ?? true; },
        pb_session: () => call(()=>{void session().start().catch(()=>{});return channelHost.epoch();}),
        pb_channel_open: (pointer,length) => call(()=>{
            const memory=services.memory(), source=admit(memory,pointer,length,1,1,223);
            void session();
            return new DataView(channelHost.open(bytes(memory,source)).buffer).getBigUint64(0, true);
        }),
        pb_channel_begin: (generation,slot,action,pointer,length) => call(()=>{
            const name=channelHost.name(generation,slot,action);
            const memory=services.memory(), source=admit(memory,pointer,length,1,1,32768);
            const data=bytes(memory,source).slice();
            channelHost.command(name,action,data.length);
            const result=begin(16,data.length,async()=>{try{await session().command(name,action,data);return {status:0,value:{}};}catch(error){return {status:error instanceof AbiError?error.status:-5};}},()=>0);
            if(action===4)channelHost.close(generation,slot);return result;
        }),
        pb_channel_take: (generation,slot) => call(()=>pending.take(generation,slot,16,()=>0)),
        pb_session_info: pointer => call(() => {
            const memory = services.memory(), output = record(memory, pointer, L.sessionInfo);
            view(memory, output).setUint32(L.sessionInfo.offsets.written, 0, true);
            const identity = services.identity?.();
            if (!identity) return -1;
            const data = new Uint8Array(L.sessionInfo.size), { offsets } = L.sessionInfo;
            data.set(identity.session, offsets.internal_id);
            const keySecret = services.sessionKeySecret?.();
            if (keySecret) {
                new DataView(data.buffer).setUint32(offsets.flags, 1, true);
                data.set(keySecret, offsets.key_secret);
            }
            publishRecord(memory, output, L.sessionInfo, data);
            return 0;
        }),
        pb_identity: pointer => call(() => {
            const memory = services.memory(), output = record(memory, pointer, L.identity);
            view(memory, output).setUint32(L.identity.offsets.written, 0, true);
            const identity = services.identity?.();
            if (!identity) return -1;
            const data = new Uint8Array(L.identity.size), result = new DataView(data.buffer);
            result.setBigUint64(8, services.work.epoch, true); data.set(identity.account, 16); data.set(identity.device, 32);
            data.set(identity.instance, 48); data.set(identity.session, 64); result.setUint32(96, 2, true);
            if (output.length >= L.identity.size) encoder.encodeInto(identity.displayName, data.subarray(L.identity.offsets.display_name));
            publishRecord(memory, output, L.identity, data); return 0;
        }),
        pb_presence: (pointer, capacity, stride, count) => call(() => {
            const memory = services.memory(), header = admit(memory, count, 1, 4, 4, 1);
            const output = recordArray(memory, pointer, capacity, stride, L.participant, false, 64); disjoint([header, output]);
            const records = view(memory, output);
            for (let i = 0; i < capacity; i++) records.setUint32(i * stride + L.participant.offsets.written, 0, true);
            const participants = session().participants; view(memory, header).setUint32(0, participants.length, true);
            if (capacity < participants.length) return -11;
            participants.forEach((participant, i) => {
                const slot = record(memory, pointer + i * stride, L.participant), data = new Uint8Array(L.participant.size);
                data.set(participant.source, L.participant.offsets.account_id);
                if (slot.length >= L.participant.size) encoder.encodeInto(participant.displayName, data.subarray(L.participant.offsets.display_name));
                publishRecord(memory, slot, L.participant, data);
            }); return 0;
        }),
        pb_quit_on_last_window: intent => {
            if (intent !== 0 && intent !== 1) return -3;
            const choice = intent === 1;
            if (quitOnLastWindow !== undefined && quitOnLastWindow !== choice) return -10;
            quitOnLastWindow = choice;
            return 0;
        },
        refreshVolumes: () => {
            const host = services.host(); host.pb_input(0);
            const status = host.pb_web_volumes();
            volumes = { status, snapshot: status ? undefined : captureResult(host.memory, host.pb_web_result(), L.volumes, volumesLayout, 16, 16 * 1024 * 1024) };
            queueVolumeChange();
        },
        pb_random_fill: (pointer, length) => call(() => {
            const memory = services.memory(), output = admit(memory, pointer, length, 1, 1, 65536);
            if (!length) return 0;
            const destination = bytes(memory, output);
            try { globalThis.crypto.getRandomValues(destination); }
            catch { destination.fill(0); return -5; }
            return 0;
        }),
        pb_host_platform: () => 3, // PB_PLATFORM_WEB, independent of the OS.
        pb_host_limit: limit => call(() => services.host().pb_web_host_limit(limit)),
        pb_log: (pointer, length) => call(() => {
            const memory = services.memory(), region = admit(memory, pointer, length, 1, 1, 65536);
            let text: string;
            try { text = decoder.decode(bytes(memory, region)); } catch { return -3; }
            services.log(text); return 0;
        }),
        pb_view_submit: (pointer, length) => call(() => {
            const memory = services.memory(), region = admit(memory, pointer, length, 1, 1, MAX_VIEW_BYTES);
            services.submit(bytes(memory, region)); return 0;
        }),
        pb_event_poll: (pointer, payload, capacity) => call(() => pollEvent(pointer, payload, capacity)),
        ...(services.waitForEvent && supportsDeadline() ? { pb_event_poll_deadline: pollDeadline } : {}),
        pb_entry_resolve_begin: (generation, slot, name, length) => call(() => {
            const memory = services.memory();
            const input = new Input(memory), nameOffset = input.text(name, length, 4096), source = input.finish();
            return begin(17, 2 * source.length + 32, () => hostCall(source,
                host => host.pb_web_entry_resolve(generation, slot, nameOffset, length),
                host => ({ entry: new Uint8Array(host.memory.buffer, host.pb_output(), 32).slice() })), catalogMount(generation, slot));
        }),
        pb_entry_resolve_take: (generation, slot, pointer) => call(() => {
            pending.admit(generation, slot, 17);
            const memory = services.memory(), output = record(memory, pointer, L.entryHandle);
            return pending.take(generation, slot, 17, value => { publishRecord(memory, output, L.entryHandle, value.entry!); return 0; });
        }),
        pb_kv_keys_begin: (entry, query, after, length) => call(() => {
            const memory = services.memory();
            const input = new Input(memory), entryOffset = input.entry(entry);
            const queryOffset = input.kvQuery(query, "keys", length !== 0), afterOffset = input.text(after, length, 511), source = input.finish();
            let count = 0;
            return begin(19, 2 * source.length + 33895, () => hostCall(source,
                host => { count = host.pb_web_kv_keys(entryOffset, queryOffset, afterOffset, length); return count < 0 ? count : 0; },
                host => bytesResult(host, count, 33895)), fileMount(source.slice(entryOffset, entryOffset + 32), 1));
        }),
        pb_kv_keys_take: (generation, slot, pointer, capacity, count) => call(() => bytesTake(generation, slot, 19, pointer, capacity, count, 33895)),
        pb_kv_read_begin: (entry, key, length, query) => call(() => {
            if (!length) return -3;
            const memory = services.memory();
            const input = new Input(memory), entryOffset = input.entry(entry), queryOffset = input.kvQuery(query, "read");
            const keyOffset = input.text(key, length, 511), source = input.finish();
            let count = 0;
            return begin(20, 2 * source.length + 61489, () => hostCall(source,
                host => { count = host.pb_web_kv_read(entryOffset, keyOffset, length, queryOffset); return count < 0 ? count : 0; },
                host => bytesResult(host, count, 61489)), fileMount(source.slice(entryOffset, entryOffset + 32), 1));
        }),
        pb_kv_read_take: (generation, slot, pointer, capacity, count) => call(() => bytesTake(generation, slot, 20, pointer, capacity, count, 61489)),
        pb_kv_put_begin: (entry, key, length, value, valueLength) => call(() => {
            if (!length) return -3;
            const memory = services.memory();
            const input = new Input(memory), entryOffset = input.entry(entry);
            const keyOffset = input.text(key, length, 511), valueOffset = input.text(value, valueLength, 61440), source = input.finish();
            return begin(21, 2 * source.length,
                () => hostCall(source, host => host.pb_web_kv_put(entryOffset, keyOffset, length, valueOffset, valueLength), () => ({})),
                fileMount(source.slice(entryOffset, entryOffset + 32), KV_WRITE));
        }),
        pb_kv_put_take: (generation, slot) => call(() => pending.take(generation, slot, 21, () => 0)),
        pb_kv_delete_begin: (entry, key, length) => call(() => {
            if (!length) return -3;
            const memory = services.memory();
            const input = new Input(memory), entryOffset = input.entry(entry), keyOffset = input.text(key, length, 511), source = input.finish();
            return begin(22, 2 * source.length,
                () => hostCall(source, host => host.pb_web_kv_delete(entryOffset, keyOffset, length), () => ({})),
                fileMount(source.slice(entryOffset, entryOffset + 32), KV_WRITE));
        }),
        pb_kv_delete_take: (generation, slot) => call(() => pending.take(generation, slot, 22, () => 0)),
        pb_bloblog_append_begin: bloblogAppend,
        pb_bloblog_append_take: (generation, slot, pointer, capacity, count) => call(() => bytesTake(generation, slot, 13, pointer, capacity, count, 104)),
        pb_bloblog_read_begin: bloblogRead,
        pb_bloblog_read_take: (generation, slot, pointer, capacity, count) => call(() => bytesTake(generation, slot, 14, pointer, capacity, count, 0xffffffff)),
        pb_capabilities: pointer => call(() => {
            const output = new Output(services.memory(), pointer, L.capabilities, [[8, L.range, 256], [24, null, 32768]]);
            const host = services.host(); host.pb_input(0);
            const status = host.pb_web_capabilities();
            return status || output.copy(host.memory, host.pb_web_result());
        }),
        pb_volumes_observe: revision => call(() => {
            const current = volumeRevision();
            if (current === undefined) return volumes?.status || -5;
            if (revision === 0n || revision > current) return -3;
            if (services.work.draining) return -10;
            services.work.cancelVolumeChanges();
            volumeWatch = revision;
            queueVolumeChange();
            return 0;
        }),
        pb_operation_dispose: (generation, slot) => call(() => pending.disposeOperation(generation, slot)),
        ...fileOperations({ memory: services.memory, host: services.host, data: pending, step: execute, authority,
            backend: () => { if (!services.files) throw new AbiError(-7); return services.files(); },
            failure: error => { if (services.fileFailure) services.fileFailure(error); else throw error; },
        }),
        pb_volumes: pointer => call(() => {
            const memory = services.memory();
            const output = new Output(memory, pointer, L.volumes, volumesLayout);
            if (!volumes) return -5;
            if (volumes.status) return volumes.status;
            const snapshot = volumes.snapshot!;
            if (!output.fits(snapshot)) return output.copySnapshot(snapshot);
            const host = services.host();
            const acquired = host.pb_web_volumes_acquire(new DataView(snapshot.prefix.buffer).getBigUint64(8, true));
            if (acquired) return acquired;
            const count = snapshot.arrays[0].count;
            const handles = new Uint8Array(host.memory.buffer, host.pb_output(), count * 8);
            const owned = { prefix: snapshot.prefix, arrays: snapshot.arrays.map(array => ({ count: array.count, bytes: array.bytes.slice() })) };
            for (let i = 0; i < count; i++) owned.arrays[0].bytes.set(handles.subarray(i * 8, i * 8 + 8), i * L.volume.size + L.volume.offsets.file);
            return output.copySnapshot(owned);
        }),
    };
}
