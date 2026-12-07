import assert from 'node:assert/strict';
import {execFileSync} from 'node:child_process';
import {mkdtemp, readFile, readdir, rm, stat} from 'node:fs/promises';
import {tmpdir} from 'node:os';
import {join} from 'node:path';
import {test} from 'node:test';
import {saveReceipt} from './garden-invitation.mjs';

test('a recipient can load the documented command from the client source release', () => {
    const output = execFileSync(process.execPath, ['scripts/garden-invitation.mjs', '--help'],
        {cwd: new URL('../', import.meta.url), encoding: 'utf8'});
    assert.match(output, /accept ENV EMAIL ACCOUNT_KEY_FILE OWNER_ID INVITATION_FILE RECEIPT_FILE/);
});

test('interrupted and concurrent receipt writes leave the final path available or complete', async t => {
    const dir = await mkdtemp(join(tmpdir(), 'garden-receipt-'));
    t.after(() => rm(dir, {recursive: true, force: true}));
    const output = join(dir, 'receipt');
    async function* interrupted() { yield Buffer.alloc(12); throw Error('interrupted'); }
    await assert.rejects(saveReceipt(output, interrupted()), /interrupted/);
    assert.deepEqual(await readdir(dir), []);

    const candidates = [Buffer.alloc(168, 1), Buffer.alloc(168, 2)];
    const attempts = await Promise.allSettled(candidates.map(bytes => saveReceipt(output, bytes)));
    const winner = attempts.findIndex(result => result.status === 'fulfilled');
    assert.notEqual(winner, -1);
    assert.equal(attempts[1 - winner].reason?.code, 'EEXIST');
    assert.deepEqual(await readFile(output), candidates[winner]);
    assert.equal((await stat(output)).mode & 0o777, 0o600);
    assert.deepEqual(await readdir(dir), ['receipt']);
});
