// Copyright 2026, Horizen Labs, Inc.
// SPDX-License-Identifier: GPL-3.0-or-later WITH Classpath-exception-2.0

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

//! zkVerify: wall-clock deadlines for the calls into the runtime.
//!
//! Once [`enable`] is called, the engines created afterwards are compiled with wasmtime epoch
//! interruption. A call made on a thread inside a [`Scope`] traps when its deadline expires, and
//! [`Scope::expired`] tells that it happened. Calls outside a scope are never interrupted.
//!
//! Only the time spent in wasm code is interrupted: a host function runs to completion, and the
//! call traps when it gets back to wasm. The deadline is wall-clock time, so it's not
//! deterministic: it must never decide whether a block is valid.

use std::{
	cell::Cell,
	collections::BTreeMap,
	sync::{
		mpsc::{self, Receiver, RecvTimeoutError, Sender},
		OnceLock,
	},
	time::Instant,
};
use wasmtime::{Engine, UpdateDeadline};

use crate::runtime::Store;

/// The epoch deadline of the calls outside a scope: never reached. The epoch counter is
/// incremented only when a deadline expires.
const NEVER: u64 = 1 << 62;

/// Tick an engine at a deadline.
type Watch = (Instant, Engine);

/// The deadlines watched by the watchdog thread.
static WATCHDOG: OnceLock<Sender<Watch>> = OnceLock::new();

thread_local! {
	/// The deadline of the calls made by this thread.
	static DEADLINE: Cell<Option<Instant>> = const { Cell::new(None) };
	/// A call of this thread was interrupted.
	static EXPIRED: Cell<bool> = const { Cell::new(false) };
}

/// Compile the engines created from now on with epoch interruption, so that the calls inside a
/// [`Scope`] can be interrupted. It must be called before any runtime is created: the calls into
/// a runtime created before can't be interrupted.
pub fn enable() {
	let _ = WATCHDOG.get_or_init(|| {
		let (tx, rx) = mpsc::channel();
		std::thread::Builder::new()
			.name("wasm-deadline".into())
			.spawn(move || watchdog(rx))
			.expect("cannot spawn the wasm deadline thread");
		tx
	});
}

/// [`enable`] was called.
pub(crate) fn enabled() -> bool {
	WATCHDOG.get().is_some()
}

/// While it lives, the calls made by this thread trap after `deadline`.
pub struct Scope {
	previous: Option<Instant>,
	previous_expired: bool,
}

impl Scope {
	/// Set the deadline of the calls made by this thread.
	pub fn enter(deadline: Instant) -> Self {
		Self {
			previous: DEADLINE.with(|d| d.replace(Some(deadline))),
			previous_expired: EXPIRED.with(|e| e.replace(false)),
		}
	}

	/// A call made inside this scope was interrupted.
	pub fn expired(&self) -> bool {
		EXPIRED.with(Cell::get)
	}
}

impl Drop for Scope {
	fn drop(&mut self) {
		DEADLINE.with(|d| d.set(self.previous));
		EXPIRED.with(|e| e.set(self.previous_expired));
	}
}

/// Set the deadline of a new store, before any code runs in it.
pub(crate) fn configure(engine: &Engine, store: &mut Store) {
	let Some(watchdog) = WATCHDOG.get() else {
		return;
	};
	let Some(deadline) = DEADLINE.with(Cell::get) else {
		store.set_epoch_deadline(NEVER);
		return;
	};
	// Woken up at every tick of the engine: other deadlines can tick it before this one.
	store.set_epoch_deadline(1);
	store.epoch_deadline_callback(move |_| {
		if Instant::now() < deadline {
			return Ok(UpdateDeadline::Continue(1));
		}
		// The callback runs on the thread that made the call.
		EXPIRED.with(|e| e.set(true));
		Err(anyhow::anyhow!("the call exceeded its deadline"))
	});
	let _ = watchdog.send((deadline, engine.clone()));
}

fn watchdog(rx: Receiver<Watch>) {
	let mut pending = BTreeMap::<Instant, Vec<Engine>>::new();
	loop {
		// Tick only once a deadline is reached on this clock: the callback checks the same one.
		let now = Instant::now();
		while let Some(entry) = pending.first_entry().filter(|e| *e.key() <= now) {
			entry.remove().iter().for_each(Engine::increment_epoch);
		}
		let next = match pending.first_key_value() {
			Some((deadline, _)) => rx.recv_timeout(deadline.saturating_duration_since(now)),
			None => rx.recv().map_err(|_| RecvTimeoutError::Disconnected),
		};
		match next {
			Ok((deadline, engine)) => {
				// The stores created by the same scope share its deadline: tick the engine once.
				let engines = pending.entry(deadline).or_default();
				if !engines.iter().any(|e| Engine::same(e, &engine)) {
					engines.push(engine);
				}
			},
			Err(RecvTimeoutError::Timeout) => {},
			Err(RecvTimeoutError::Disconnected) => return,
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::{Config, InstantiationStrategy, RuntimeBlob, Semantics};
	use sc_executor_common::wasm_runtime::{WasmModule, DEFAULT_HEAP_ALLOC_STRATEGY};
	use std::time::Duration;

	/// `spin` never returns, `count` loops a million times.
	const WAT: &str = r#"
		(module
			(memory (export "memory") 17)
			(global (export "__heap_base") i32 (i32.const 1048576))
			(func (export "spin") (param i32 i32) (result i64)
				(loop $l (br $l))
				(i64.const 0))
			(func (export "count") (param i32 i32) (result i64)
				(local $i i32)
				(loop $l
					(local.set $i (i32.add (local.get $i) (i32.const 1)))
					(br_if $l (i32.lt_u (local.get $i) (i32.const 1000000))))
				(i64.const 0)))
	"#;

	fn runtime() -> impl WasmModule {
		enable();
		let blob = RuntimeBlob::uncompress_if_needed(&wat::parse_str(WAT).unwrap()).unwrap();
		crate::create_runtime::<()>(
			blob,
			Config {
				allow_missing_func_imports: true,
				cache_path: None,
				semantics: Semantics {
					instantiation_strategy: InstantiationStrategy::RecreateInstance,
					deterministic_stack_limit: None,
					canonicalize_nans: false,
					parallel_compilation: true,
					heap_alloc_strategy: DEFAULT_HEAP_ALLOC_STRATEGY,
					wasm_multi_value: false,
					wasm_bulk_memory: false,
					wasm_reference_types: false,
					wasm_simd: false,
				},
			},
		)
		.unwrap()
	}

	fn call(runtime: &impl WasmModule, method: &str) -> bool {
		runtime.new_instance().unwrap().call(method, &[]).is_ok()
	}

	#[test]
	fn interrupt_a_call_that_exceeds_its_deadline() {
		let runtime = runtime();
		let start = Instant::now();
		let scope = Scope::enter(start + Duration::from_millis(200));
		assert!(!call(&runtime, "spin"));
		assert!(scope.expired());
		assert!(start.elapsed() < Duration::from_secs(5));
		// Only to this scope.
		drop(scope);
		let scope = Scope::enter(Instant::now() + Duration::from_secs(60));
		assert!(!scope.expired());
	}

	#[test]
	fn leave_alone_the_calls_within_their_deadline_or_without_one() {
		let runtime = runtime();
		assert!(call(&runtime, "count"));
		let scope = Scope::enter(Instant::now() + Duration::from_secs(60));
		assert!(call(&runtime, "count"));
		assert!(!scope.expired());
		drop(scope);
		// The deadline of another thread ticks the engine: the calls here go on.
		let other = std::thread::scope(|s| {
			s.spawn(|| {
				let scope = Scope::enter(Instant::now() + Duration::from_millis(50));
				(call(&runtime, "spin"), scope.expired())
			})
			.join()
			.unwrap()
		});
		assert_eq!(other, (false, true));
		let scope = Scope::enter(Instant::now() + Duration::from_secs(60));
		assert!(call(&runtime, "count"));
		assert!(!scope.expired());
	}

	#[test]
	fn restore_the_outer_scope() {
		let runtime = runtime();
		let deadline = Instant::now() + Duration::from_secs(60);
		let outer = Scope::enter(deadline);
		let inner = Scope::enter(Instant::now() + Duration::from_millis(50));
		assert!(!call(&runtime, "spin"));
		assert!(inner.expired());
		drop(inner);
		assert_eq!(DEADLINE.with(Cell::get), Some(deadline));
		assert!(!outer.expired());
	}
}
