// Copyright 2026, Horizen Labs, Inc.

// This program is free software: you can redistribute it and/or modify
// it under the terms of the GNU General Public License as published by
// the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.

// This program is distributed in the hope that it will be useful,
// but WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See the
// GNU General Public License for more details.

// You should have received a copy of the GNU General Public License
// along with this program. If not, see <https://www.gnu.org/licenses/>.

//! The worker process: it runs `VerifierPrecheckApi::verify` on the on-chain runtime code,
//! without any chain state but the one carried by the jobs. It's killed by the supervisor when
//! it takes too long.

use super::protocol::{read_frame, write_frame, Request, Response, Verdict};
use crate::{heap_alloc_strategy, FullWasmExecutor};
use codec::{Decode, Encode};
use sc_executor::RuntimeVersionOf;
use sp_core::traits::{CallContext, CodeExecutor, RuntimeCode, WrappedRuntimeCode};
use sp_state_machine::BasicExternalities;
use sp_storage::Storage;
use std::sync::Arc;
use verifier_precheck_runtime_api::{PrecheckError, PrecheckWork, VERIFY_METHOD};

struct Loaded {
    executor: FullWasmExecutor,
    code_hash: Vec<u8>,
    code: Arc<Vec<u8>>,
    heap_pages: Option<u64>,
}

impl Loaded {
    fn new(
        code_hash: Vec<u8>,
        code: Arc<Vec<u8>>,
        heap_pages: Option<u64>,
        default_heap_pages: Option<u64>,
        cache_path: Option<String>,
    ) -> Result<Self, String> {
        let strategy = heap_alloc_strategy(default_heap_pages);
        let mut builder = FullWasmExecutor::builder()
            .with_onchain_heap_alloc_strategy(strategy)
            .with_offchain_heap_alloc_strategy(strategy)
            .with_max_runtime_instances(1)
            .with_runtime_cache_size(1);
        if let Some(path) = cache_path {
            builder = builder.with_cache_path(path);
        }
        let loaded = Self {
            executor: builder.build(),
            code_hash,
            code,
            heap_pages,
        };
        // Compile the runtime now, so that the verification time doesn't include it.
        let _ = loaded
            .with_runtime_code(|code| {
                loaded
                    .executor
                    .runtime_version(&mut BasicExternalities::default(), code)
            })
            .map_err(|e| e.to_string())?;
        Ok(loaded)
    }

    fn with_runtime_code<R>(&self, f: impl FnOnce(&RuntimeCode) -> R) -> R {
        let fetcher = WrappedRuntimeCode(self.code.as_slice().into());
        f(&RuntimeCode {
            code_fetcher: &fetcher,
            heap_pages: self.heap_pages,
            hash: self.code_hash.clone(),
        })
    }

    fn verify(&self, work: &PrecheckWork) -> Verdict {
        let storage = Storage {
            top: work.state.iter().cloned().collect(),
            children_default: Default::default(),
        };
        self.with_runtime_code(|runtime_code| {
            for job in &work.jobs {
                // Each job runs alone, with its own copy of the key and of the state: the work
                // carries them once, so the copies never pile up in the runtime heap.
                let Some(input) = work.input(job) else {
                    return Verdict::Trapped(format!("no key with index {}", job.vk));
                };
                let data = input.encode();
                let mut ext = BasicExternalities::new(storage.clone());
                let (res, _) = self.executor.call(
                    &mut ext,
                    runtime_code,
                    VERIFY_METHOD,
                    &data,
                    CallContext::Offchain,
                );
                let res = match res {
                    Ok(res) => res,
                    Err(e) => return Verdict::Trapped(e.to_string()),
                };
                match Result::<(), PrecheckError>::decode(&mut res.as_slice()) {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => return Verdict::Invalid(format!("{e:?}")),
                    Err(e) => return Verdict::Trapped(format!("cannot decode the result: {e}")),
                }
            }
            Verdict::Valid
        })
    }
}

/// Serve the supervisor's requests on stdin/stdout until stdin is closed.
pub fn run_worker() -> Result<(), String> {
    let mut stdin = std::io::stdin().lock();
    let mut stdout = std::io::stdout().lock();
    let mut loaded: Option<Loaded> = None;
    while let Some(request) = read_frame::<Request>(&mut stdin).map_err(|e| e.to_string())? {
        let response = match request {
            Request::Load {
                code_hash,
                code,
                heap_pages,
                default_heap_pages,
                cache_path,
            } => {
                loaded = None;
                Response::Loaded(
                    Loaded::new(code_hash, code, heap_pages, default_heap_pages, cache_path)
                        .map(|l| loaded = Some(l)),
                )
            }
            Request::Verify(work) => Response::Verified(match &loaded {
                Some(l) => l.verify(&work),
                None => Verdict::Trapped("no runtime loaded".into()),
            }),
        };
        write_frame(&mut stdout, &response).map_err(|e| e.to_string())?;
    }
    Ok(())
}
