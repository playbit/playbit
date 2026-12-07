import { AbiError } from './guest-memory.ts';
import { maxBloblogUploads } from './bloblog.ts';
import { encodeId, validId } from './identifier.ts';
import { openMetadata } from './storage-format.ts';
import type { Deployment } from './release-channel.ts';

export interface AppendScope { deployment: Deployment; account: string }
export type AppendAuthority = { kind: 'session'; session: string; build: string; proof?: number[]; replica?: string }
    | { kind: 'personal'; session: string; incarnation: string } | { kind: 'user'; session: string };
export interface AppendIntent { volume: string; log: string; append: string; authority: AppendAuthority }
export interface QueuedAppend extends AppendIntent { sequence: number; bytes: Uint8Array<ArrayBuffer> }
export type AppendRefusal = -2 | -3 | -7 | -10;
interface Receipt { sequence: number; digest: string; refusal?: AppendRefusal }
interface Counters { last: number; count: number }

export const appendChannel = 'playbit-bloblog';
function key(scope: AppendScope, ...parts: (string | number)[]): IDBValidKey[] {
    return [scope.deployment, scope.account, ...parts];
}
function identity(scope: AppendScope, intent: AppendIntent): IDBValidKey[] {
    return key(scope, 'id', intent.volume, intent.log, intent.append);
}
function validIntent(intent: AppendIntent): boolean {
    const grant = intent?.authority;
    return validId(intent?.volume, 16) && validId(intent?.log, 15) && validId(intent?.append, 16)
        && validId(grant?.session, 32) && (grant.kind === 'session' && validId(grant.build, 32)
            && (grant.proof === undefined || Array.isArray(grant.proof) && grant.proof.length === 64
                && grant.proof.every(byte => Number.isInteger(byte) && byte >= 0 && byte <= 255))
            && (grant.replica === undefined || validId(grant.replica, 16))
            || grant.kind === 'personal' && validId(grant.incarnation, 16) || grant.kind === 'user');
}
function read<T>(request: IDBRequest<T>): Promise<T> {
    return new Promise((resolve, reject) => {
        request.onsuccess = () => resolve(request.result);
        request.onerror = () => reject(request.error);
    });
}
async function transaction<T>(mode: IDBTransactionMode, run: (store: IDBObjectStore) => Promise<T>): Promise<T> {
    const database = await openMetadata('playbit-ap', 'credentials', 'playbit.web.ap-credentials');
    try {
        const tx = database.transaction('appends', mode, { durability: 'strict' });
        const finished = new Promise<void>((resolve, reject) => {
            tx.oncomplete = () => resolve();
            tx.onabort = () => reject(tx.error ?? Error('Local append transaction aborted'));
        });
        try {
            const [value] = await Promise.all([run(tx.objectStore('appends')), finished]);
            return value;
        } catch (error) {
            try { tx.abort(); } catch { /* The transaction may already have aborted. */ }
            await finished.catch(() => {});
            throw error;
        }
    } finally { database.close(); }
}
function counters(value: Counters | undefined): Counters {
    if (!value) return { last: 0, count: 0 };
    if (!Number.isSafeInteger(value.last) || !Number.isSafeInteger(value.count) || value.count < 0
        || value.count > 1024 || value.count > value.last) throw new AbiError(-12);
    return value;
}
function digest(bytes: Uint8Array<ArrayBuffer>): Promise<string> {
    return crypto.subtle.digest('SHA-256', bytes).then(hash => encodeId(new Uint8Array(hash)));
}
function notify(scope: AppendScope, kind: 'queued' | 'receipt', sequence?: number): void {
    const channel = new BroadcastChannel(appendChannel);
    try { channel.postMessage({ ...scope, kind, sequence }); } finally { channel.close(); }
}
export async function enqueueAppend(scope: AppendScope, intent: AppendIntent, bytes: Uint8Array<ArrayBuffer>): Promise<number> {
    if (!validId(scope.account, 16) || !validIntent(intent) || !bytes.length || bytes.length > 65536) throw new AbiError(-3);
    const hash = await digest(bytes);
    const admission = `playbit-append-admission:${scope.deployment}:${scope.account}`;
    return navigator.locks.request(admission, async () => {
        // Wake before writing. If this guest exits, the reader acquires the lock
        // after the transaction has either committed or rolled back.
        notify(scope, 'queued');
        return transaction('readwrite', async store => {
            const id = identity(scope, intent);
            const prior: Receipt | undefined = await read(store.get(id));
            if (prior) {
                if (prior.digest !== hash) throw new AbiError(-10);
                if (!Number.isSafeInteger(prior.sequence) || prior.sequence < 0) throw new AbiError(-12);
                if (prior.refusal === -10) throw new AbiError(-10);
                return prior.sequence;
            }
            const control = key(scope, 'state');
            const { last, count } = counters(await read(store.get(control)));
            if (count >= 1024 || last === Number.MAX_SAFE_INTEGER) throw new AbiError(-9);
            const sequence = last + 1;
            store.add(intent, key(scope, 'queue', sequence));
            store.add(bytes, key(scope, 'bytes', sequence));
            store.add({ sequence, digest: hash }, id);
            store.put({ last: sequence, count: count + 1 }, control);
            return sequence;
        });
    });
}

export async function queuedAppends(scope: AppendScope, eligible: (intent: AppendIntent, sequence: number) => boolean, limit = maxBloblogUploads): Promise<QueuedAppend[]> {
    const admission = `playbit-append-admission:${scope.deployment}:${scope.account}`;
    const rows = await navigator.locks.request(admission, { mode: 'shared' }, () => transaction('readonly', async store => {
        const range = IDBKeyRange.bound(key(scope, 'queue', 1), key(scope, 'queue', Number.MAX_SAFE_INTEGER));
        const rows = await new Promise<{ sequence: number; intent: AppendIntent }[]>((resolve, reject) => {
            const rows: { sequence: number; intent: AppendIntent }[] = [];
            const request = store.openCursor(range);
            request.onerror = () => reject(request.error);
            request.onsuccess = () => {
                const cursor = request.result;
                if (cursor) {
                    const sequence = (cursor.key as number[])[3]!;
                    if (!validIntent(cursor.value) || !Number.isSafeInteger(sequence) || sequence <= 0) { reject(new AbiError(-12)); return; }
                    if (eligible(cursor.value, sequence)) rows.push({ sequence, intent: cursor.value });
                }
                if (cursor && rows.length < limit) cursor.continue();
                else resolve(rows);
            };
        });
        return Promise.all(rows.map(async ({ intent, sequence }) => {
            const bytes = await read(store.get(key(scope, 'bytes', sequence)));
            const receipt: Receipt | undefined = await read(store.get(identity(scope, intent)));
            if (!(bytes instanceof Uint8Array) || !(bytes.buffer instanceof ArrayBuffer) || !bytes.length || bytes.length > 65536 || receipt?.sequence !== sequence) throw new AbiError(-12);
            return { ...intent, sequence, bytes: new Uint8Array(bytes.buffer, bytes.byteOffset, bytes.byteLength), digest: receipt.digest };
        }));
    }));
    for (const row of rows) if (await digest(row.bytes) !== row.digest) throw new AbiError(-12);
    return rows;
}

export async function recordAppendResult(scope: AppendScope, row: QueuedAppend, refusal?: AppendRefusal): Promise<void> {
    const hash = await digest(row.bytes);
    await transaction('readwrite', async store => {
        const id = identity(scope, row), control = key(scope, 'state');
        const receipt: Receipt | undefined = await read(store.get(id));
        if (receipt?.digest !== hash || receipt.sequence !== row.sequence && receipt.sequence !== 0) throw new AbiError(-12);
        if (!receipt.sequence) return;
        const settled = refusal === undefined || refusal === -10;
        if (!settled && receipt.refusal !== undefined) return;
        if (settled) {
            const { last, count } = counters(await read(store.get(control)));
            if (!count) throw new AbiError(-12);
            store.delete(key(scope, 'queue', row.sequence));
            store.delete(key(scope, 'bytes', row.sequence));
            // On a conflict AP holds different bytes. This is the recovery copy.
            if (refusal === -10) store.add(row.bytes, key(scope, 'conflict', row.volume, row.log, row.append));
            store.put({ last, count: count - 1 }, control);
        }
        store.put({ sequence: settled ? 0 : row.sequence, digest: hash, refusal: refusal ?? receipt.refusal }, id);
        // Receipt readers queue behind this transaction even if the publisher exits.
        notify(scope, 'receipt', row.sequence);
    });
}
export async function waitForAppend(scope: AppendScope, intent: AppendIntent, sequence: number, signal?: AbortSignal): Promise<void> {
    const channel = new BroadcastChannel(appendChannel);
    let changed = Promise.withResolvers<void>();
    const wake = () => changed.resolve();
    channel.onmessage = ({ data }) => {
        if (data?.kind === 'receipt' && data.account === scope.account && data.deployment === scope.deployment
            && data.sequence === sequence) wake();
    };
    signal?.addEventListener('abort', wake);
    try {
        for (;;) {
            const receipt: Receipt | undefined = await transaction('readonly', store => read(store.get(identity(scope, intent))));
            if (!receipt) throw new AbiError(-12);
            if (receipt.refusal !== undefined) throw new AbiError(receipt.refusal);
            if (receipt.sequence === 0) return;
            if (signal?.aborted) throw new AbiError(-13);
            await changed.promise;
            changed = Promise.withResolvers<void>();
        }
    } finally { channel.close(); signal?.removeEventListener('abort', wake); }
}
