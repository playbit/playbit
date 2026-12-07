// Accept one named Garden filesystem invitation with the selected Playbit account.
// Node 25+. The ordinary account sign-in key stays in an owner-only file.
import {createHash, createPublicKey, randomBytes, verify} from 'node:crypto';
import {constants} from 'node:fs';
import {link, open, unlink} from 'node:fs/promises';
import {dirname, join} from 'node:path';
import {pathToFileURL} from 'node:url';
import {accountSigningKey, parseAccountKey} from '../playbit/platform/web/src/account-key.ts';
import {ApConnection} from '../playbit/platform/web/src/ap-connection.ts';
import {WebSocketTransport} from '../playbit/platform/web/src/ap-transport.ts';
import {encodeId, decodeId} from '../playbit/platform/web/src/identifier.ts';
import {channel, configuration} from '../playbit/platform/web/src/release-channel.ts';

async function read(path, limit, secret = false) {
    const file = await open(path, constants.O_RDONLY | constants.O_NOFOLLOW | constants.O_NONBLOCK);
    try {
        const stat = await file.stat();
        if (!stat.isFile() || stat.size > limit || (secret && (stat.uid !== process.getuid() || (stat.mode & 0o077)))) {
            throw Error('Expected a bounded regular file and a private account key file');
        }
        const bytes = Buffer.alloc(limit + 1);
        const {bytesRead} = await file.read(bytes);
        if (bytesRead > limit || bytesRead !== stat.size) throw Error('Input file changed');
        return bytes.subarray(0, bytesRead);
    } finally { await file.close(); }
}

const sha = bytes => createHash('sha256').update(bytes).digest();

// Check the named inviter and full bootstrap before signing the targeted offer.
async function accept(client, account, key, owner, packet, issuer) {
    if (packet.length !== 2256) throw Error('Invalid Garden invitation length');
    const invite = packet.subarray(0, 2088), offer = packet.subarray(2088);
    if (!invite.subarray(0, 8).equals(Buffer.from('GRDNINV1')) ||
        !offer.subarray(0, 8).equals(Buffer.from('GRDNOFR1')) ||
        !offer.subarray(8, 24).equals(decodeId(owner)) || !invite.subarray(24, 40).equals(decodeId(owner)) ||
        owner === account || !offer.subarray(24, 40).equals(decodeId(account)) ||
        !offer.subarray(40, 72).equals(sha(invite))) throw Error('Invitation owner, recipient or filesystem differs');
    if (invite.subarray(8, 24).every(b => b === 0) || invite.subarray(1992, 2024).every(b => b === 0)) {
        throw Error('Invalid Garden filesystem or policy');
    }
    const proof = (purpose, id, bytes) => sha(Buffer.concat([Buffer.from('garden.fs.account.v1\0'), Buffer.of(purpose), decodeId(id), sha(bytes)]));
    const digest = proof(5, account, offer);
    const signer = await accountSigningKey(parseAccountKey(key));
    const acceptance = await crypto.subtle.sign('Ed25519', signer.privateKey, digest);
    const response = await client.request({op:'accept_garden_filesystem_invitation', operation_id:encodeId(randomBytes(16)),
        required_features:['garden-fs-invitation.v1'], offer:offer.toString('hex'), acceptance:Buffer.from(acceptance).toString('hex')});
    if (!response.ok || !/^[0-9a-f]{336}$/.test(response.data?.attestation)) throw Error('Playbit declined the invitation');
    const receipt = Buffer.from(response.data.attestation, 'hex');
    if (!receipt.subarray(0, 8).equals(Buffer.from('GRDNCNS1')) || !receipt.subarray(8, 40).equals(sha(offer)) ||
        !receipt.subarray(72, 104).equals(signer.publicKey)) throw Error('Playbit returned a different attestation');
    const publicKey = bytes => createPublicKey({format:'der', type:'spki',
        key:Buffer.concat([Buffer.from('302a300506032b6570032100', 'hex'), bytes])});
    if (!verify(null, receipt.subarray(0, 104), publicKey(issuer), receipt.subarray(104)) ||
        !verify(null, proof(1, owner, invite.subarray(0, 2024)), publicKey(receipt.subarray(40, 72)), invite.subarray(2024))) {
        throw Error('Invalid Playbit attestation or filesystem bootstrap signature');
    }
    return receipt;
}

export async function acceptAt(selected, url, email, key, owner, packet, issuer) {
    let transport;
    const client = new ApConnection(selected, {
        credentialStore: 'memory',
        transportFactory: () => (transport = new WebSocketTransport(url)),
    });
    try {
        const status = await client.signInWithKey({email, accountKey:key});
        if (!status.connected || !status.account) throw Error('Sign-in failed');
        return await accept(client, status.account, key, owner, packet, issuer);
    } finally { transport?.close(); }
}

// Publish only a fully synced receipt. Retries and concurrent accepts never replace a file.
export async function saveReceipt(output, receipt) {
    const parent = dirname(output);
    const staged = join(parent, '.garden-receipt-' + randomBytes(16).toString('hex'));
    const file = await open(staged, 'wx', 0o600);
    try {
        try { await file.writeFile(receipt); await file.sync(); } finally { await file.close(); }
        await link(staged, output);
    } finally { await unlink(staged); }
    const dir = await open(parent, 'r');
    try { await dir.sync(); } finally { await dir.close(); }
}

async function main(args) {
    const usage = 'Usage: node scripts/garden-invitation.mjs accept ENV EMAIL ACCOUNT_KEY_FILE OWNER_ID INVITATION_FILE RECEIPT_FILE';
    if (args.length === 1 && args[0] === '--help') { console.log(usage); return; }
    const [action, env, email, keyFile, owner, invitation, output] = args;
    if (args.length !== 7 || action !== 'accept') throw Error(usage);
    const selected = channel(env);
    const packet = await read(invitation, 2256);
    const key = (await read(keyFile, 128, true)).toString('utf8').trim();
    const issuerFile = selected === 'public' ? 'issuer.public' : 'testing-issuer.public';
    const issuer = await read(new URL('../playbit/platform/macos/examples/' + issuerFile, import.meta.url), 32);
    const receipt = await acceptAt(selected, 'wss://' + configuration(selected).ap_hostname + '/', email, key, owner, packet, issuer);
    await saveReceipt(output, receipt);
}
if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
    main(process.argv.slice(2)).catch(error => { console.error(error.message); process.exitCode = 1; });
}
