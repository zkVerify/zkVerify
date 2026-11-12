// This script checks that the block author pre-checks the proofs it receives on the p2p
// interface, rejecting those which take longer to verify than `--proof-precheck-timeout-ms`.
// Network (see network_defs/precheck_timeout.toml):
// - alice: the only validator, with a 5 ms pre-check timeout;
// - eve: a full node, where the pre-check is off.
// An SP1 proof takes tens of milliseconds to verify: it's submitted to eve, which admits it in
// its pool and gossips it to alice, which must reject it. Since alice is the only author, the
// proof must never be included in a block.
// Since the pre-check fails open when it cannot run, this also proves that it actually runs.

const ReturnCode = {
    Ok: 1,
    ErrRejectedByEve: 2,
    ErrNotBroadcast: 3,
    ErrIncluded: 4,
    ErrInAlicePool: 5,
    ErrNotBannedByAlice: 6,
};

// Substrate's author RPC error code for a temporarily banned transaction.
const RPC_TEMPORARILY_BANNED = 1012;
// How long to wait for eve to gossip the transaction.
const BROADCAST_TIMEOUT_MS = 30000;
// Blocks to wait after the broadcast: enough for alice to reject the transaction, or to include
// it if it had admitted it.
const BLOCKS_TO_WAIT = 5;

const { init_api, BLOCK_TIME } = require('zkv-lib');
const { PROOF: SP1_PROOF, PUBS: SP1_PUBS, VK: SP1_VK } = require('./sp1_data.js');

async function waitNewBlocks(api, count) {
    return new Promise(async (resolve) => {
        let seen = 0;
        const unsub = await api.rpc.chain.subscribeNewHeads((header) => {
            seen += 1;
            console.log(`alice: block #${header.number} (${seen}/${count + 1})`);
            // The first notification is the current best block.
            if (seen > count) {
                unsub();
                resolve();
            }
        });
    });
}

async function run(nodeName, networkInfo, _args) {
    const eveApi = await init_api(zombie, nodeName, networkInfo);
    const { wsUri, userDefinedTypes } = networkInfo.nodesByName['alice'];
    const aliceApi = await zombie.connect(wsUri, userDefinedTypes);

    const keyring = new zombie.Keyring({ type: 'sr25519' });
    const alice = keyring.addFromUri('//Alice');

    const submission = eveApi.tx.settlementSp1Pallet.submitProof({ 'Vk': SP1_VK }, SP1_PROOF, SP1_PUBS, null);

    let broadcast = false;
    let included = false;
    let onBroadcast;
    const broadcastSeen = new Promise((resolve) => { onBroadcast = resolve; });
    let unsub;
    try {
        unsub = await submission.signAndSend(alice, ({ status }) => {
            console.log(`eve: transaction status ${status.type}`);
            if (status.isBroadcast) {
                broadcast = true;
                onBroadcast();
            } else if (status.isInBlock) {
                included = true;
            }
        });
    } catch (error) {
        console.log(`ERROR: eve rejected the SP1 proof: ${error}`);
        return ReturnCode.ErrRejectedByEve;
    }
    const hash = submission.hash.toHex();
    console.log(`eve: SP1 proof admitted [${hash}]`);

    await Promise.race([broadcastSeen, new Promise((r) => setTimeout(r, BROADCAST_TIMEOUT_MS))]);
    if (!broadcast) {
        unsub();
        console.log('ERROR: eve has not gossiped the SP1 proof');
        return ReturnCode.ErrNotBroadcast;
    }

    await waitNewBlocks(aliceApi, BLOCKS_TO_WAIT);
    unsub();
    if (included) {
        console.log('ERROR: the SP1 proof has been included in a block');
        return ReturnCode.ErrIncluded;
    }
    const pending = await aliceApi.rpc.author.pendingExtrinsics();
    if (pending.some((xt) => xt.hash.toHex() === hash)) {
        console.log('ERROR: the SP1 proof is in alice\'s pool');
        return ReturnCode.ErrInAlicePool;
    }

    // Alice must have banned the transaction when rejecting it.
    try {
        await aliceApi.rpc.author.submitExtrinsic(submission);
        console.log('ERROR: alice admitted the SP1 proof submitted by RPC');
        return ReturnCode.ErrNotBannedByAlice;
    } catch (error) {
        console.log(`alice: re-submission rejected: ${error}`);
        if (error.code !== RPC_TEMPORARILY_BANNED) {
            console.log('ERROR: expected the SP1 proof to be banned by alice');
            return ReturnCode.ErrNotBannedByAlice;
        }
    }

    return ReturnCode.Ok;
}

module.exports = { run }
