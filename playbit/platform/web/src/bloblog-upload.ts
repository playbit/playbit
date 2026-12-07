import type { ApConnection } from './ap-connection.ts';
import { openAccountMetadata, readAccountMutation, requireAccountAuthority } from './account-outbox.ts';
import { appendChannel, queuedAppends, recordAppendResult, type AppendRefusal, type AppendScope, type QueuedAppend } from './bloblog-outbox.ts';
import { maxBloblogUploads } from './bloblog.ts';
import { AbiError } from './guest-memory.ts';
import { deriveSessionKeys, sessionProof } from './invitation.ts';
import { encodeId } from './identifier.ts';
import { personalSelections } from './personal.ts';
import type { RecoveryState } from './recovery.ts';
import type { Deployment } from './release-channel.ts';

async function authorize(account: string, row: QueuedAppend): Promise<void> {
    await requireAccountAuthority(account);
    const grant = row.authority;
    if (grant.kind === 'session') return; // AP checks this exact session and build at commit.
    const metadata = await openAccountMetadata<RecoveryState>('recovery');
    try {
        const { state } = await readAccountMutation(metadata, account);
        if (state?.deleted_volumes?.includes(row.volume)) throw new AbiError(-2);
        if (grant.kind === 'user' && !state?.catalog.scopes?.some(scope => scope.kind === 'session'
            && scope.id === grant.session && scope.user_volume === row.volume)) throw new AbiError(-2);
    } finally { metadata.database.close(); }
    if (grant.kind === 'personal') {
        const selections = await personalSelections(account);
        if (!selections[grant.session]?.some(item => item.volume === row.volume && item.write
            && item.incarnation === grant.incarnation)) throw new AbiError(-2);
    }
}

export class BloblogPublisher {
    private readonly channel = new BroadcastChannel(appendChannel);
    private readonly retry = new Map<string, { at: number; delay: number }>();
    private timer?: ReturnType<typeof setTimeout>;
    private running?: Promise<void>;
    private changed = false;
    private signal?: () => void;
    private stopped = false;
    private generation = -1;
    private readonly sessions = new Map<string, Promise<string | undefined>>();
    private readonly deployment: Deployment;
    private readonly connection: ApConnection;
    constructor(deployment: Deployment, connection: ApConnection) {
        this.deployment = deployment;
        this.connection = connection;
        this.channel.onmessage = ({ data }) => {
            if (data?.kind === 'queued' && data.deployment === deployment) this.wake();
        };
    }
    wake(): void {
        if (this.stopped) return;
        this.changed = true;
        this.signal?.();
        clearTimeout(this.timer);
        if (this.running) return;
        this.running = this.drain().catch(() => this.schedule(5000)).finally(() => {
            this.running = undefined;
            if (this.changed) this.wake();
        });
    }
    async stop(): Promise<void> {
        this.stopped = true;
        this.signal?.();
        clearTimeout(this.timer);
        this.channel.close();
        await this.running;
    }
    private schedule(ms: number): void {
        clearTimeout(this.timer);
        if (!this.stopped) this.timer = setTimeout(() => this.wake(), ms);
    }
    private async drain(): Promise<void> {
        this.changed = false;
        const identity = await this.connection.credentialStore('active');
        const token = identity?.authToken;
        if (token?.length !== 72 || this.stopped) return;
        const scope = { deployment: this.deployment, account: encodeId(new Uint8Array(token.slice(0, 16))) };
        // An older tab can still have its own SharedWorker after a browser release.
        await navigator.locks.request(`playbit-bloblog:${scope.deployment}:${scope.account}`, async () => {
            const active = new Map<number, { log: string; done: Promise<boolean> }>();
            try {
                while (!this.stopped) {
                    this.changed = false;
                    // Use one eligibility decision per log for the entire asynchronous cursor scan.
                    const now = Date.now(), busy = new Map(active);
                    const delayed = new Set<string>();
                    for (const [log, { at }] of this.retry) if (at > now) delayed.add(log);
                    const capacity = maxBloblogUploads - busy.size;
                    const rows = capacity > 0 ? await queuedAppends(scope, (row, sequence) =>
                        !busy.has(sequence) && !delayed.has(row.volume + '/' + row.log), capacity) : [];
                    for (const row of rows) {
                        const log = row.volume + '/' + row.log;
                        // Keep the predecessor from the scan even if it failed while IndexedDB was reading.
                        let previous: Promise<boolean> | undefined;
                        let predecessor = 0;
                        for (const [seq, job] of busy) if (seq < row.sequence && seq > predecessor && job.log === log) {
                            previous = job.done;
                            predecessor = seq;
                        }
                        const done = this.upload(scope, row, previous).then(success => {
                            active.delete(row.sequence);
                            if (success) this.retry.delete(log);
                            else if ((this.retry.get(log)?.at ?? 0) <= Date.now()) {
                                const delay = Math.min(30000, 2 * (this.retry.get(log)?.delay ?? 125));
                                this.retry.set(log, { delay, at: Date.now() + delay });
                            }
                            this.changed = true;
                            this.signal?.();
                            return success;
                        });
                        const job = { log, done };
                        busy.set(row.sequence, job); active.set(row.sequence, job);
                    }
                    if (this.stopped || this.changed) continue;
                    if (active.size < maxBloblogUploads) {
                        const next = Math.min(...Array.from(this.retry.values(), item => item.at).filter(at => at > now));
                        if (Number.isFinite(next)) this.schedule(Math.max(0, next - Date.now()));
                    }
                    if (!active.size) return;
                    const changed = Promise.withResolvers<void>();
                    this.signal = changed.resolve;
                    await changed.promise;
                    this.signal = undefined;
                }
            } finally { await Promise.all(Array.from(active.values(), job => job.done)); }
        });
    }
    private async openSession(account: string, grant: Extract<QueuedAppend['authority'], { kind: 'session' }>, generation: number): Promise<string | undefined> {
        if (this.generation !== generation) {
            this.sessions.clear();
            this.generation = generation;
        }
        const key = account + '/' + grant.session + '/' + grant.build;
        const opened = this.sessions.get(key);
        if (opened) return opened;
        const pending = (async () => {
            let proof = grant.proof, replica = grant.replica;
            if (!proof) {
                const metadata = await openAccountMetadata<RecoveryState>('recovery');
                try {
                    const { state } = await readAccountMutation(metadata, account);
                    const invitation = state?.catalog.invitations.find(item => item.session.id === grant.session);
                    if (!invitation) throw Error('Saved session invitation is unavailable');
                    const keys = await deriveSessionKeys(Uint8Array.from(invitation.seed));
                    if (keys.session_id !== grant.session) throw Error('Saved session identity changed');
                    proof = await sessionProof(keys.privateKey, account);
                    replica = invitation.session.shared_volume ?? invitation.session.root_volume;
                } finally { metadata.database.close(); }
            }
            await this.connection.request({ op: 'open_session', operation_id: encodeId(crypto.getRandomValues(new Uint8Array(16))),
                session_id: grant.session, build_id: grant.build, proof }, undefined, generation, replica);
            return replica;
        })();
        if (this.sessions.size >= maxBloblogUploads) this.sessions.delete(this.sessions.keys().next().value!);
        this.sessions.set(key, pending);
        try { return await pending; }
        catch (error) {
            if (this.sessions.get(key) === pending) this.sessions.delete(key);
            throw error;
        }
    }
    private async upload(scope: AppendScope, row: QueuedAppend, previous?: Promise<boolean>): Promise<boolean> {
        let refusal: AppendRefusal | undefined;
        try {
            const { account } = scope;
            const status = await this.connection.connect({ account });
            if (this.stopped || this.connection.account !== account) return false;
            const grant = row.authority;
            await authorize(account, row);
            const replica = grant.kind === 'session' ? await this.openSession(account, grant, status.connectionCount) : undefined;
            await this.connection.publishBloblog({ op: 'publish_bloblog', operation_id: encodeId(crypto.getRandomValues(new Uint8Array(16))),
                volume_id: row.volume, log_id: row.log, append_id: row.append,
                session_id: grant.kind === 'session' ? grant.session : null, build_id: grant.kind === 'session' ? grant.build : null,
            }, row.bytes, status.connectionCount, async () => {
                if (previous && !await previous) throw Error('Earlier append is still pending');
                await authorize(account, row);
                if (this.stopped || this.connection.account !== account) throw Error('Append account retired');
            }, replica);
        } catch (error) {
            const failure = error as { code?: string; serviceCode?: string } | null | undefined;
            if (failure?.code === 'bloblog-denied' || error instanceof AbiError && error.status === -2) refusal = -2;
            else if (failure?.code === 'bloblog-refused') {
                switch (failure.serviceCode) {
                    case 'operation_conflict': refusal = -10; break;
                    case 'append_access_denied': refusal = -2; break;
                    case 'invalid_request': refusal = -3; break;
                    case 'unsupported_feature': case 'unsupported_operation': refusal = -7; break;
                    default: return false;
                }
            } else return false;
        }
        try {
            await recordAppendResult(scope, row, refusal);
            return refusal === undefined || refusal === -10;
        } catch { return false; }
    }
}
