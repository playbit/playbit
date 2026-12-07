import { enqueueAppend, queuedAppends, recordAppendResult, waitForAppend } from '../src/bloblog-outbox.ts';
import { BloblogPublisher } from '../src/bloblog-upload.ts';
import { encodeId } from '../src/identifier.ts';
import { openMetadata } from '../src/storage-format.ts';

export async function bloblogOutboxCases() {
    const id = length => encodeId(crypto.getRandomValues(new Uint8Array(length)));
    const token = crypto.getRandomValues(new Uint8Array(72));
    const scope = { deployment: 'public', account: encodeId(token.subarray(0, 16)) };
    const first = { volume: id(16), log: id(15), append: id(16), authority: {
        kind: 'session', session: id(32), build: id(32), replica: id(16), proof: Array(64).fill(7) } };
    const rows = [first, ...Array.from({ length: 16 }, () => ({ ...first, append: id(16) }))];
    const denied = rows[3], conflict = rows[14], payload = new Uint8Array([1, 255, 3]);
    const check = (value, message) => { if (!value) throw Error(message); };
    async function conflictRecord(mode, request) {
        const db = await openMetadata('playbit-ap', 'credentials', 'playbit.web.ap-credentials');
        try {
            return await new Promise((resolve, reject) => {
                const tx = db.transaction('appends', mode);
                const record = request(tx.objectStore('appends'), [scope.deployment, scope.account, 'conflict', conflict.volume, conflict.log, conflict.append]);
                tx.oncomplete = () => resolve(record.result);
                tx.onabort = () => reject(tx.error);
            });
        } finally { db.close(); }
    }
    // The guest exits after local admission, before its AP receipt exists.
    async function admit(intent) {
        const guest = new Worker(new URL('./account-outbox-browser.js', import.meta.url), { type: 'module' });
        try {
            await new Promise((resolve, reject) => {
                guest.onmessage = ({ data }) => data.error ? reject(Error(data.error)) : resolve();
                guest.onerror = event => reject(Error(event.message));
                guest.postMessage({ bloblogGuest: { scope, intent, payload } });
            });
        } finally { guest.terminate(); }
    }
    await admit(first);
    check((await queuedAppends(scope, () => true)).length === 1, 'Departing guest lost an accepted append');
    check(!(await queuedAppends({ ...scope, account: id(16) }, () => true)).length, 'Queue crossed accounts');
    const before = await enqueueAppend(scope, first, payload);
    check(before > 0, 'Local admission claimed remote durability');
    try { await enqueueAppend(scope, first, new Uint8Array([9])); throw Error('Changed append was admitted'); }
    catch (error) { if (error.status !== -10) throw error; }
    const seen = [], attempts = new Map(), full = Promise.withResolvers(), release = Promise.withResolvers(), firstStaged = Promise.withResolvers();
    let active = 0, peak = 0, sessionOpens = 0, restored = false;
    const connection = {
        account: scope.account, credentialStore: async () => ({ authToken: token }),
        connect: async () => ({ connectionCount: 1 }),
        async request(operation) {
            check(operation.op === 'open_session' && operation.proof.every(byte => byte === 7), 'Lost session admission after guest exit');
            sessionOpens++;
        },
        async publishBloblog(operation, bytes, _generation, commit) {
            const append = operation.append_id;
            check(operation.session_id === first.authority.session && operation.build_id === first.authority.build, 'Lost admitted session or build');
            check(bytes.every((byte, i) => byte === payload[i]), 'Retry changed the frozen bytes');
            active++; peak = Math.max(peak, active);
            try {
                if (append === first.append) firstStaged.resolve();
                if (active === 16) full.resolve();
                await release.promise; await commit();
                attempts.set(append, 1 + (attempts.get(append) ?? 0));
                if (append === denied.append && !restored) throw Object.assign(Error('Read-only log'), { code: 'bloblog-denied' });
                if (append === conflict.append) throw Object.assign(Error('ID conflict'), { code: 'bloblog-refused', serviceCode: 'operation_conflict' });
                if (!seen.includes(append)) seen.push(append);
                if (append === first.append && attempts.get(append) === 1) throw Error('Lost receipt after durable AP commit');
                return { database_clock: 1n, policy_revision: 1n };
            } finally { active--; }
        },
    };
    const publisher = new BloblogPublisher(scope.deployment, connection);
    try {
        const receipt = waitForAppend(scope, first, before);
        publisher.wake();
        await firstStaged.promise;
        for (const row of rows.slice(1)) await admit(row);
        const [candidate] = await queuedAppends(scope, row => row.append === conflict.append, 1);
        await conflictRecord('readwrite', (store, key) => store.add('prior recovery bytes', key));
        try { await recordAppendResult(scope, candidate, -10); throw Error('Overwrote an existing recovery copy'); }
        catch (error) { if (error.name !== 'ConstraintError') throw error; }
        check(await conflictRecord('readonly', (store, key) => store.get(key)) === 'prior recovery bytes', 'Failed archive lost prior bytes');
        const [pending] = await queuedAppends(scope, row => row.append === conflict.append, 1);
        check(pending.sequence === candidate.sequence && pending.bytes.length === payload.length && pending.bytes.every((b, i) => b === payload[i]), 'Failed archive lost queued bytes');
        await conflictRecord('readwrite', (store, key) => store.delete(key));
        const refused = waitForAppend(scope, denied, before + 3).then(() => 0, error => error.status);
        const rejected = waitForAppend(scope, conflict, before + 14).then(() => 0, error => error.status);
        await full.promise; release.resolve();
        await receipt;
        check(await refused === -2 && seen.length === 3, 'Denied append lost its error or FIFO position');
        restored = true;
        await waitForAppend(scope, rows[16], before + 16);
        check(await rejected === -10, 'AP ID conflict did not reach the handle');
        check(peak === 16 && sessionOpens === 1, 'Wrong concurrent upload or session admission count');
        check(seen.join() === rows.filter(row => row !== conflict).map(row => row.append).join(), 'Wrong canonical log order');
        check(attempts.get(first.append) === 2 && attempts.get(conflict.append) === 1, 'Wrong retry or duplicate');
        try { await enqueueAppend(scope, conflict, payload); throw Error('Lost remote ID conflict on reopen'); }
        catch (error) { if (error.status !== -10) throw error; }
        check(!(await queuedAppends(scope, () => true)).length && await enqueueAppend(scope, first, payload) === 0, 'Receipt lost on reopen');
        await recordAppendResult(scope, candidate);
        const saved = await conflictRecord('readonly', (store, key) => store.get(key));
        check(saved instanceof Uint8Array && saved.length === payload.length && saved.every((byte, i) => byte === payload[i]), 'Missing conflicting bytes after reopen');
        return { peak, firstAttempts: attempts.get(first.append), denied: -2, conflict: -10, committed: seen.length };
    } finally {
        await publisher.stop();
        const db = await openMetadata('playbit-ap', 'credentials', 'playbit.web.ap-credentials');
        try { await new Promise((resolve, reject) => {
            const tx = db.transaction('appends', 'readwrite');
            tx.objectStore('appends').delete(IDBKeyRange.bound([scope.deployment, scope.account], [scope.deployment, scope.account, []]));
            tx.oncomplete = resolve; tx.onabort = () => reject(tx.error);
        }); } finally { db.close(); }
    }
}
