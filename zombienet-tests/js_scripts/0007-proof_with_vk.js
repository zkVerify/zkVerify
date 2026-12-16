const ReturnCode = {
    Ok: 1,
    ErrProofVerificationFailed: 2,
    ErrAcceptAnUnregisteredHash: 3,
    ErrVkRegistrationFailed: 4,
    ErrWrongKeyHash: 5,
    ErrProofVerificationHashFailed: 6,
    ErrWrongStatementHash: 7,
    ErrUnregisteredHashNotRejectedByPool: 8,
};

// Substrate's author RPC error code for a transaction whose validity cannot be determined.
const RPC_UNKNOWN_VALIDITY = 1011;
// `UnknownTransaction::Custom` code of the pre-check for a proof whose vk is not registered.
const PRECHECK_UNKNOWN_VK = 'Custom(203)';
// Attempts to submit a proof with the hash of the vk that has just been registered.
const SUBMIT_BY_HASH_ATTEMPTS = 3;

const { init_api, submitProof, registerVk, receivedEvents, BLOCK_TIME } = require('zkv-lib')
const { PROOF: ULTRAPLONK_PROOF, PUBS: ULTRAPLONK_PUBS, VK: VK_ULTRAPLONK, VKEY_HASH: ULTRAPLONK_VKEY_HASH,
    STATEMENT_HASH: ULTRAPLONK_STATEMENT_HASH } = require('./ultraplonk_data.js');

async function run(nodeName, networkInfo, _args) {
    const api = await init_api(zombie, nodeName, networkInfo);

    // Create a keyring instance
    const keyring = new zombie.Keyring({ type: 'sr25519' });
    const alice = keyring.addFromUri('//Alice');

    // Should accept proof with valid VK
    let events = (await submitProof(api.tx.settlementUltraplonkPallet, alice, { 'Vk': VK_ULTRAPLONK }, ULTRAPLONK_PROOF, ULTRAPLONK_PUBS)).events;
    if (!receivedEvents(events)) {
        return ReturnCode.ErrProofVerificationFailed;
    };
    if (ULTRAPLONK_STATEMENT_HASH != events[0].data[0]) {
        console.log(`Wrong statement hash ${ULTRAPLONK_STATEMENT_HASH} != ${events[0].data[0]}`);
        return ReturnCode.ErrWrongStatementHash;
    }

    // Should reject proof with un unregistered VK hash: the pool must not even admit it, because
    // the proof cannot be pre-checked without the vk. It must not be banned either, since the
    // same extrinsic becomes valid once the vk is registered.
    const unregistered = await api.tx.settlementUltraplonkPallet
        .submitProof({ 'Hash': ULTRAPLONK_VKEY_HASH }, ULTRAPLONK_PROOF, ULTRAPLONK_PUBS, null)
        .signAsync(alice);
    for (const attempt of ['first', 'second']) {
        try {
            await api.rpc.author.submitExtrinsic(unregistered);
            console.log(`ERROR: ${attempt} submission with an unregistered vk hash admitted in the pool`);
            return ReturnCode.ErrAcceptAnUnregisteredHash;
        } catch (error) {
            console.log(`${attempt} submission with an unregistered vk hash rejected: ${error}`);
            const reason = `${error.data} ${error.message}`;
            if (error.code !== RPC_UNKNOWN_VALIDITY || !reason.includes(PRECHECK_UNKNOWN_VK)) {
                console.log('ERROR: expected the pool to drop it for the unknown vk, without a ban');
                return ReturnCode.ErrUnregisteredHashNotRejectedByPool;
            }
        }
    }

    console.log(`Registering VK`);

    events = (await registerVk(api.tx.settlementUltraplonkPallet, alice, VK_ULTRAPLONK)).events;
    if (!receivedEvents(events)) {
        console.log(`Failed register VK`);
        return ReturnCode.ErrVkRegistrationFailed;
    };

    const vkHash = events[0].data[0];
    if (ULTRAPLONK_VKEY_HASH != vkHash) {
        console.log(`Wrong statement vkhash ${ULTRAPLONK_VKEY_HASH} != ${vkHash}`);
        return ReturnCode.ErrWrongKeyHash;
    }

    // The pool admits the proof only if the vk is registered at the block it validates against,
    // which may be for a moment still the parent of the block with the registration: retry.
    for (let attempt = 1; attempt <= SUBMIT_BY_HASH_ATTEMPTS; attempt++) {
        const result = await submitProof(api.tx.settlementUltraplonkPallet, alice, { 'Hash': ULTRAPLONK_VKEY_HASH }, ULTRAPLONK_PROOF, ULTRAPLONK_PUBS);
        events = result.events;
        if (receivedEvents(result)) {
            break;
        }
        console.log(`Proof with the registered vk hash not verified (attempt ${attempt})`);
        await new Promise((r) => setTimeout(r, BLOCK_TIME));
    }
    if (!receivedEvents(events)) {
        return ReturnCode.ErrProofVerificationHashFailed;
    };
    if (ULTRAPLONK_STATEMENT_HASH != events[0].data[0]) {
        return ReturnCode.ErrWrongStatementHash;
    }

    // Any return value different from 1 is considered an error
    return ReturnCode.Ok;
}

module.exports = { run }

