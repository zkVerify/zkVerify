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

//! The supervisor: a pool of worker processes, each one driven by a dedicated thread that
//! enforces the time limit and kills the worker when it's exceeded.

use super::{
    protocol::{read_frame, write_frame, Request, Response, Verdict},
    PrecheckConfig, LOG_TARGET,
};
use futures::channel::oneshot;
use std::{
    io::BufReader,
    process::{Child, ChildStdin, Command, Stdio},
    sync::{
        mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TrySendError},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};
use verifier_precheck_runtime_api::PrecheckWork;

/// How long a worker may take to start and compile a runtime.
const LOAD_TIMEOUT: Duration = Duration::from_secs(120);

/// A pre-check request: the jobs extracted from an extrinsic and the runtime to run them with.
#[derive(Debug)]
pub struct Job {
    /// Identifies the runtime code.
    pub code_hash: Vec<u8>,
    /// The runtime code.
    pub code: Arc<Vec<u8>>,
    /// The runtime heap pages.
    pub heap_pages: Option<u64>,
    /// The jobs.
    pub work: Arc<PrecheckWork>,
}

/// The pre-check result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Every job succeeded.
    Valid,
    /// Every job ran within the time limit, and some failed: the first failure.
    Invalid(String),
    /// A job trapped.
    Trapped(String),
    /// The jobs exceeded the time limit.
    Timeout,
    /// The worker died while running the jobs.
    Crashed,
    /// The pre-check could not run (e.g. the worker cannot start).
    Unavailable(String),
    /// The job wasn't run: the queue was full, or the job waited too long for a worker.
    Busy,
}

/// A job, its reply channel and when it was queued.
type Queued = (Job, oneshot::Sender<Outcome>, Instant);

/// Handle to the worker pool.
pub struct Precheck {
    queue: SyncSender<Queued>,
}

impl Precheck {
    /// Start `config.workers` dispatcher threads. The worker processes are spawned lazily.
    pub fn new(config: PrecheckConfig) -> Self {
        let (queue, rx) = mpsc::sync_channel::<Queued>(config.queue_capacity.max(1));
        let rx = Arc::new(Mutex::new(rx));
        for i in 0..config.workers.max(1) {
            let rx = rx.clone();
            let config = config.clone();
            let _ = std::thread::Builder::new()
                .name(format!("proof-precheck-{i}"))
                .spawn(move || dispatch(config, rx))
                .expect("cannot spawn the proof pre-check thread");
        }
        Self { queue }
    }

    /// Run the job in a worker, or give up with [`Outcome::Busy`] if the queue is full.
    pub async fn check(&self, job: Job) -> Outcome {
        let (tx, rx) = oneshot::channel();
        match self.queue.try_send((job, tx, Instant::now())) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) => return Outcome::Busy,
            Err(TrySendError::Disconnected(_)) => {
                return Outcome::Unavailable("no dispatcher".into())
            }
        }
        rx.await
            .unwrap_or_else(|_| Outcome::Unavailable("dispatcher stopped".into()))
    }
}

fn dispatch(config: PrecheckConfig, rx: Arc<Mutex<Receiver<Queued>>>) {
    let mut slot = Slot::default();
    loop {
        let next = match rx.lock() {
            Ok(rx) => rx.recv(),
            Err(_) => return,
        };
        let Ok((job, reply, queued_at)) = next else {
            return;
        };
        let started = Instant::now();
        // A job that waited for the workers to compile a runtime, at start or after a runtime
        // upgrade, doesn't tell that we are overloaded: count its wait from the end of the load.
        let waited = started.saturating_duration_since(
            slot.loaded_at
                .map_or(queued_at, |loaded_at| loaded_at.max(queued_at)),
        );
        if waited > config.max_queue_wait || reply.is_canceled() {
            log::debug!(
                target: LOG_TARGET,
                "precheck-stat kind=shed thread={:?} jobs={} queue_us={}",
                std::thread::current().name().unwrap_or_default(),
                job.work.jobs.len(),
                waited.as_micros(),
            );
            let _ = reply.send(Outcome::Busy);
            continue;
        }
        let spawn = slot.worker.is_none();
        let load = slot.needs_load(&job);
        let mut outcome = slot.run(&config, &job);
        if matches!(outcome, Outcome::Unavailable(_)) && slot.worker.is_none() {
            // The idle worker could have died for reasons unrelated to this job: retry once
            // with a fresh one.
            outcome = slot.run(&config, &job);
        }
        log::debug!(
            target: LOG_TARGET,
            "precheck-stat kind=dispatch thread={:?} jobs={} queue_us={} run_us={} spawn={spawn} \
             load={load} outcome={outcome:?}",
            std::thread::current().name().unwrap_or_default(),
            job.work.jobs.len(),
            waited.as_micros(),
            started.elapsed().as_micros(),
        );
        let _ = reply.send(outcome);
    }
}

/// The worker of a dispatcher thread.
#[derive(Default)]
struct Slot {
    worker: Option<Worker>,
    /// When this thread was last done loading a runtime in its worker, whatever the result.
    loaded_at: Option<Instant>,
}

impl Slot {
    /// Tell if the worker has to load the runtime of `job` before running it.
    fn needs_load(&self, job: &Job) -> bool {
        self.worker
            .as_ref()
            .map_or(true, |w| w.loaded.as_ref() != Some(&job.code_hash))
    }

    /// Run `job` in the worker, spawning it and loading the runtime of the job if needed.
    fn run(&mut self, config: &PrecheckConfig, job: &Job) -> Outcome {
        let load = self.needs_load(job);
        let worker = match &mut self.worker {
            Some(w) => w,
            None => match Worker::spawn(config) {
                Ok(w) => self.worker.insert(w),
                Err(e) => return Outcome::Unavailable(format!("cannot spawn the worker: {e}")),
            },
        };
        if load {
            let load = Request::Load {
                code_hash: job.code_hash.clone(),
                code: job.code.clone(),
                heap_pages: job.heap_pages,
                default_heap_pages: config.default_heap_pages,
                cache_path: config
                    .cache_path
                    .as_ref()
                    .map(|p| p.to_string_lossy().into_owned()),
            };
            let res = worker.request(&load, LOAD_TIMEOUT);
            self.loaded_at = Some(Instant::now());
            match res {
                Ok(Response::Loaded(Ok(()))) => worker.loaded = Some(job.code_hash.clone()),
                Ok(Response::Loaded(Err(e))) => {
                    // The worker dropped its previous runtime before trying this one.
                    worker.loaded = None;
                    return Outcome::Unavailable(format!("cannot load the runtime: {e}"));
                }
                res => {
                    log::warn!(target: LOG_TARGET, "worker failed to load the runtime: {res:?}");
                    self.worker = None;
                    return Outcome::Unavailable("the worker failed to load the runtime".into());
                }
            }
        }
        match worker.request(&Request::Verify(job.work.clone()), config.timeout) {
            Ok(Response::Verified(verdict)) => match verdict {
                Verdict::Valid => Outcome::Valid,
                Verdict::Invalid(e) => Outcome::Invalid(e),
                Verdict::Trapped(e) => Outcome::Trapped(e),
            },
            Err(WorkerError::Timeout) => {
                self.worker = None;
                Outcome::Timeout
            }
            Err(WorkerError::Send) => {
                // The worker was already gone when we sent the job.
                self.worker = None;
                Outcome::Unavailable("the worker is gone".into())
            }
            Ok(Response::Loaded(_)) | Err(WorkerError::Crashed) => {
                self.worker = None;
                Outcome::Crashed
            }
        }
    }
}

#[derive(Debug)]
enum WorkerError {
    Send,
    Timeout,
    Crashed,
}

struct Worker {
    child: Child,
    stdin: ChildStdin,
    responses: Receiver<Response>,
    loaded: Option<Vec<u8>>,
}

impl Worker {
    fn spawn(config: &PrecheckConfig) -> std::io::Result<Self> {
        let (program, args) = &config.worker_command;
        let mut child = Command::new(program)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()?;
        let stdin = child.stdin.take().expect("stdin is piped; qed");
        let stdout = child.stdout.take().expect("stdout is piped; qed");
        let (tx, responses) = mpsc::channel();
        let _ = std::thread::Builder::new()
            .name("proof-precheck-reader".into())
            .spawn(move || {
                let mut stdout = BufReader::new(stdout);
                // Stop on EOF or on a malformed message: dropping `tx` signals the crash.
                while let Ok(Some(response)) = read_frame::<Response>(&mut stdout) {
                    if tx.send(response).is_err() {
                        break;
                    }
                }
            })?;
        Ok(Self {
            child,
            stdin,
            responses,
            loaded: None,
        })
    }

    fn request(&mut self, request: &Request, timeout: Duration) -> Result<Response, WorkerError> {
        write_frame(&mut self.stdin, request).map_err(|_| WorkerError::Send)?;
        self.responses.recv_timeout(timeout).map_err(|e| match e {
            RecvTimeoutError::Timeout => WorkerError::Timeout,
            RecvTimeoutError::Disconnected => WorkerError::Crashed,
        })
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::time::Instant;
    use verifier_precheck_runtime_api::{PrecheckJob, PrecheckOp};

    // Frames of `Response::Loaded(Ok(()))` and `Response::Verified(Verdict::Valid)`.
    const LOADED: &str = r"\002\000\000\000\000\000";
    const VALID: &str = r"\002\000\000\000\001\000";

    /// A fake worker: a shell script that answers with canned frames.
    fn config(script: String, timeout: Duration) -> PrecheckConfig {
        PrecheckConfig {
            timeout,
            workers: 1,
            queue_capacity: 16,
            max_queue_wait: Duration::from_secs(60),
            worker_command: ("sh".into(), vec!["-c".into(), script]),
            cache_path: None,
            default_heap_pages: None,
        }
    }

    fn job() -> Job {
        Job {
            code_hash: vec![1],
            code: Arc::new(vec![0; 16]),
            heap_pages: None,
            work: Arc::new(PrecheckWork {
                vks: vec![vec![]],
                state: vec![],
                jobs: vec![PrecheckJob {
                    verifier: 1,
                    op: PrecheckOp::RegisterVk,
                    vk: 0,
                    proof: vec![],
                    pubs: vec![],
                }],
            }),
        }
    }

    fn check(precheck: &Precheck) -> Outcome {
        futures::executor::block_on(precheck.check(job()))
    }

    #[test]
    fn report_the_worker_verdict() {
        let precheck = Precheck::new(config(
            format!("printf '{LOADED}{VALID}{VALID}'; sleep 30"),
            Duration::from_secs(10),
        ));
        assert_eq!(check(&precheck), Outcome::Valid);
        // Same runtime: no reload, the worker is reused.
        assert_eq!(check(&precheck), Outcome::Valid);
    }

    #[test]
    fn kill_the_worker_on_timeout() {
        let precheck = Precheck::new(config(
            format!("printf '{LOADED}'; sleep 30"),
            Duration::from_millis(200),
        ));
        let start = Instant::now();
        assert_eq!(check(&precheck), Outcome::Timeout);
        assert!(start.elapsed() < Duration::from_secs(5));
        // A fresh worker serves the next request.
        assert_eq!(check(&precheck), Outcome::Timeout);
    }

    #[test]
    fn report_a_crash() {
        // Read the first byte of the `Verify` request and die.
        let precheck = Precheck::new(config(
            format!("printf '{LOADED}'; head -c 1 >/dev/null; exit 1"),
            Duration::from_secs(10),
        ));
        assert_eq!(check(&precheck), Outcome::Crashed);
    }

    #[test]
    fn be_unavailable_when_the_worker_cannot_start() {
        let mut config = config(String::new(), Duration::from_secs(1));
        config.worker_command = ("/nonexistent/worker".into(), vec![]);
        let precheck = Precheck::new(config);
        assert!(matches!(check(&precheck), Outcome::Unavailable(_)));
    }

    #[test]
    fn be_unavailable_when_the_runtime_does_not_load() {
        // `Response::Loaded(Err("e"))`
        let precheck = Precheck::new(config(
            r"printf '\004\000\000\000\000\001\004e'; sleep 30".into(),
            Duration::from_secs(1),
        ));
        assert!(matches!(check(&precheck), Outcome::Unavailable(_)));
    }

    #[test]
    fn shed_jobs_that_waited_too_long() {
        let mut config = config(
            format!("printf '{LOADED}'; sleep 30"),
            Duration::from_millis(500),
        );
        config.max_queue_wait = Duration::from_millis(50);
        let precheck = Precheck::new(config);
        std::thread::scope(|s| {
            let first = s.spawn(|| check(&precheck));
            std::thread::sleep(Duration::from_millis(100));
            // Waits for the first job to time out: longer than `max_queue_wait`.
            assert_eq!(check(&precheck), Outcome::Busy);
            assert_eq!(first.join().expect("no panic"), Outcome::Timeout);
        });
    }

    #[test]
    fn not_shed_jobs_that_waited_for_the_runtime_to_load() {
        // The load takes longer than `max_queue_wait`.
        let mut config = config(
            format!("sleep 0.5; printf '{LOADED}{VALID}{VALID}'; sleep 30"),
            Duration::from_secs(10),
        );
        config.max_queue_wait = Duration::from_millis(100);
        let precheck = Precheck::new(config);
        std::thread::scope(|s| {
            let first = s.spawn(|| check(&precheck));
            std::thread::sleep(Duration::from_millis(100));
            assert_eq!(check(&precheck), Outcome::Valid);
            assert_eq!(first.join().expect("no panic"), Outcome::Valid);
        });
    }

    #[test]
    fn be_busy_when_the_queue_is_full() {
        let mut config = config(
            format!("printf '{LOADED}'; sleep 30"),
            Duration::from_secs(1),
        );
        config.queue_capacity = 1;
        let precheck = Precheck::new(config);
        std::thread::scope(|s| {
            let running = s.spawn(|| check(&precheck));
            std::thread::sleep(Duration::from_millis(100));
            let queued = s.spawn(|| check(&precheck));
            std::thread::sleep(Duration::from_millis(100));
            let start = Instant::now();
            assert_eq!(check(&precheck), Outcome::Busy);
            assert!(start.elapsed() < Duration::from_millis(100));
            assert_eq!(running.join().expect("no panic"), Outcome::Timeout);
            assert_eq!(queued.join().expect("no panic"), Outcome::Timeout);
        });
    }
}
