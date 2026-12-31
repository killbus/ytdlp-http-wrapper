//! Bounded resident worker pool with backpressure and observable slot health:
//! per-slot exclusive leases (requests serialize within a worker, run
//! concurrently across workers), deadline-bounded queue waits ending in
//! `WORKER_POOL_SATURATED`, first-available slot selection, lazy replenishment.

use std::{
    fmt,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex as StdMutex,
    },
    time::Duration,
};

use tokio::{
    sync::{Mutex, Notify},
    time::Instant,
};
use tokio_util::sync::CancellationToken;
use tracing::warn;

use crate::{
    models::RunResponse,
    resident_worker::{ResidentWorker, ResidentWorkerConfig, ResidentWorkerError},
};

/// Absolute deadline exceeded before execution (HTTP 503 in the executor).
pub const WORKER_POOL_SATURATED: &str = "WORKER_POOL_SATURATED";

/// How the worker call is bounded; `Deadline` also bounds the queue wait.
enum ExecutionBudget {
    Deadline(Instant),
    RelativeTimeout(Option<Duration>),
}

/// Per-slot state: live worker -> `Idle`/`Busy`, missing worker with retained
/// retirement reason -> `Retired`, missing worker without one -> `Absent`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SlotState {
    Idle,
    Busy,
    Retired,
    Absent,
}

/// Health view of one slot; `retired_reason` is `Some` iff state is `Retired`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SlotHealth {
    pub worker_id: String,
    pub state: SlotState,
    pub retired_reason: Option<&'static str>,
}

/// Pool health snapshot. The per-slot reason is the single source of truth.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct PoolHealth {
    pub capacity: usize,
    pub slots: Vec<SlotHealth>,
    pub replacements: u64,
    pub retires: u64,
}

struct PoolSlot {
    config: ResidentWorkerConfig,
    /// `None` == no live worker stored; the pair (`worker`, `retired_reason`)
    /// is the authoritative slot state.
    worker: Mutex<Option<ResidentWorker>>,
    /// Retained retirement reason (std mutex for the lock-free health read).
    retired_reason: StdMutex<Option<&'static str>>,
    /// The exclusive per-slot lease; mirrored for the health snapshot.
    busy: AtomicBool,
    has_worker: AtomicBool,
}

impl PoolSlot {
    fn new(config: ResidentWorkerConfig) -> Self {
        Self {
            config,
            worker: Mutex::new(None),
            retired_reason: StdMutex::new(None),
            busy: AtomicBool::new(false),
            has_worker: AtomicBool::new(false),
        }
    }

    /// Lock-free derivation: leased -> `Busy`, live worker -> `Idle`,
    /// retained reason -> `Retired`, otherwise `Absent`.
    fn state(&self) -> SlotState {
        if self.busy.load(Ordering::Acquire) {
            SlotState::Busy
        } else if self.has_worker.load(Ordering::Acquire) {
            SlotState::Idle
        } else if self.retired_reason().is_some() {
            SlotState::Retired
        } else {
            SlotState::Absent
        }
    }

    /// Poison-tolerant read: a panicked holder's value is recovered (it is
    /// `Copy` and written on every settle path).
    fn retired_reason(&self) -> Option<&'static str> {
        *self
            .retired_reason
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn set_retired_reason(&self, reason: Option<&'static str>) {
        *self
            .retired_reason
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = reason;
    }
}

/// Shared pool state, `Arc`-shared with the leases it hands out so a lease
/// can settle and release its slot from `Drop` without a `&pool` reference.
struct PoolCore {
    slots: Vec<PoolSlot>,
    /// First slot's worker_id (capacity is always >= 1 by boot validation).
    primary_worker_id: String,
    capacity: usize,
    generation_id: String,
    shutting_down: AtomicBool,
    replacements: AtomicU64,
    retires: AtomicU64,
    /// Backpressure wake source: notified on every lease release and
    /// replenishment.
    wake: Notify,
    /// Leases currently held; observability / future drain support.
    active_leases: AtomicU64,
}

impl PoolCore {
    fn health(&self) -> PoolHealth {
        PoolHealth {
            capacity: self.capacity,
            slots: self
                .slots
                .iter()
                .map(|slot| {
                    let state = slot.state();
                    SlotHealth {
                        worker_id: slot.config.worker_id.clone(),
                        state,
                        retired_reason: (state == SlotState::Retired)
                            .then(|| slot.retired_reason())
                            .flatten(),
                    }
                })
                .collect(),
            replacements: self.replacements.load(Ordering::Acquire),
            retires: self.retires.load(Ordering::Acquire),
        }
    }

    /// Records a slot retirement: retained reason, no live worker, `retires`
    /// counter, structured log line (never with request data).
    fn retire_slot(&self, slot_index: usize, reason: &'static str, cancelled: bool) {
        let slot = &self.slots[slot_index];
        slot.set_retired_reason(Some(reason));
        slot.has_worker.store(false, Ordering::Release);
        self.retires.fetch_add(1, Ordering::AcqRel);
        warn!(
            worker_id = %slot.config.worker_id, retired_reason = reason, cancelled,
            "resident worker slot retired"
        );
    }

    fn replacement_ready(&self, slot_index: usize) {
        let slot = &self.slots[slot_index];
        slot.has_worker.store(true, Ordering::Release);
        slot.set_retired_reason(None);
        self.replacements.fetch_add(1, Ordering::AcqRel);
        self.wake.notify_waiters();
    }
}

/// The bounded pool. Dispatches only touch the `Arc`-shared `PoolCore`, so no
/// pool-wide lock is held across the backpressure `Notify` await.
pub struct ResidentWorkerPool {
    core: Arc<PoolCore>,
}

impl ResidentWorkerPool {
    /// Builds a pool without starting its slots. Slot `i` gets `worker_id`
    /// `worker-1` .. `worker-N` for `capacity > 1`; for `capacity == 1` the
    /// base config's `worker_id` is preserved verbatim (facade compatibility).
    pub fn for_config(base: &ResidentWorkerConfig, capacity: usize) -> Self {
        let slots: Vec<PoolSlot> = (0..capacity)
            .map(|index| {
                let mut config = base.clone();
                if capacity > 1 {
                    config.worker_id = format!("worker-{}", index + 1);
                }
                PoolSlot::new(config)
            })
            .collect();
        Self {
            core: Arc::new(PoolCore {
                generation_id: base.generation_id.clone(),
                // Zero-slot pools are impossible (boot validation), so fall
                // back to the base config's id rather than indexing slots[0].
                primary_worker_id: slots
                    .first()
                    .map(|slot| slot.config.worker_id.clone())
                    .unwrap_or_else(|| base.worker_id.clone()),
                capacity,
                slots,
                shutting_down: AtomicBool::new(false),
                replacements: AtomicU64::new(0),
                retires: AtomicU64::new(0),
                wake: Notify::new(),
                active_leases: AtomicU64::new(0),
            }),
        }
    }

    pub fn capacity(&self) -> usize {
        self.core.capacity
    }

    /// `true` once `shutdown` has been called; the compatibility facade maps
    /// this to its `ShuttingDown` status before any per-slot state.
    pub fn is_shutting_down(&self) -> bool {
        self.core.shutting_down.load(Ordering::Acquire)
    }

    pub fn generation_id(&self) -> &str {
        &self.core.generation_id
    }

    /// The first slot's `worker_id`, reported by the compatibility facade so
    /// existing callers keep the single-worker field value.
    pub fn primary_worker_id(&self) -> &str {
        &self.core.primary_worker_id
    }

    /// Starts every unstarted slot concurrently: one `tokio::spawn` per slot,
    /// every `JoinHandle` awaited in index order (no sibling handshake
    /// abandoned; first error in deterministic slot order wins). On any
    /// failure all workers started by THIS call are shut down concurrently
    /// and every attempted slot is left `Absent`.
    pub async fn start(&self) -> Result<(), ResidentWorkerError> {
        let handles: Vec<_> = self
            .core
            .slots
            .iter()
            .enumerate()
            .filter(|(_, slot)| !slot.has_worker.load(Ordering::Acquire))
            .map(|(index, slot)| {
                let config = slot.config.clone();
                (
                    index,
                    slot.config.worker_id.clone(),
                    tokio::spawn(async move { ResidentWorker::start(config).await }),
                )
            })
            .collect();
        let attempted: Vec<usize> = handles.iter().map(|(index, _, _)| *index).collect();
        let mut started: Vec<(usize, ResidentWorker)> = Vec::new();
        let mut failure: Option<ResidentWorkerError> = None;
        for (index, worker_id, handle) in handles {
            let error = match handle.await {
                Ok(Ok(worker)) => {
                    started.push((index, worker));
                    continue;
                }
                Ok(Err(error)) => format!("{error}"),
                Err(join_error) => format!("start task panicked: {join_error}"),
            };
            warn!(worker_id = %worker_id, error = %error, "resident worker slot failed to start");
            failure.get_or_insert_with(|| {
                ResidentWorkerError::manager_error(
                    "WORKER_SPAWN_FAILURE",
                    format!("slot {worker_id}: {error}"),
                )
            });
        }
        if let Some(error) = failure {
            // Partial-start cleanup: concurrent shutdown of every worker
            // started by this call; every attempted slot left `Absent` so a
            // retry starts clean.
            let shutdowns: Vec<_> = started
                .into_iter()
                .map(|(index, worker)| {
                    tokio::spawn(async move { (index, worker.shutdown().await) })
                })
                .collect();
            for shutdown in shutdowns {
                match shutdown.await {
                    Ok((_, Ok(()))) => {}
                    Ok((index, Err(shutdown_error))) => warn!(
                        worker_id = %self.core.slots[index].config.worker_id,
                        error = %shutdown_error,
                        "resident worker slot shutdown failed during partial-start cleanup"
                    ),
                    Err(join_error) => warn!(error = %join_error, "slot cleanup task panicked"),
                }
            }
            for index in attempted {
                let slot = &self.core.slots[index];
                slot.has_worker.store(false, Ordering::Release);
                slot.set_retired_reason(None);
            }
            return Err(error);
        }
        for (index, worker) in started {
            let slot = &self.core.slots[index];
            *slot.worker.lock().await = Some(worker);
            slot.has_worker.store(true, Ordering::Release);
            slot.set_retired_reason(None);
        }
        self.core.wake.notify_waiters();
        Ok(())
    }

    /// Dispatches one admitted request against an absolute deadline
    /// (request-start `Instant` + timeout): queue and replacement time count
    /// against it, the worker receives only the remaining duration.
    pub async fn dispatch(
        &self,
        request_id: &str,
        args: Vec<String>,
        deadline: Instant,
    ) -> Result<RunResponse, ResidentWorkerError> {
        self.dispatch_with_cancellation(request_id, args, deadline, CancellationToken::new())
            .await
    }

    /// Dispatches with a caller-owned cancellation trigger: cancellation
    /// while queued aborts with `WORKER_CANCELLED`; during execution it is
    /// forwarded into the worker so the process tree is terminated and reaped
    /// BEFORE the lease releases and the temp directory settles.
    pub async fn dispatch_with_cancellation(
        &self,
        request_id: &str,
        args: Vec<String>,
        deadline: Instant,
        cancel: CancellationToken,
    ) -> Result<RunResponse, ResidentWorkerError> {
        self.dispatch_inner(
            request_id,
            args,
            ExecutionBudget::Deadline(deadline),
            cancel,
            None,
        )
        .await
    }

    pub(crate) async fn dispatch_with_work_deadline(
        &self,
        request_id: &str,
        args: Vec<String>,
        deadline: Instant,
        work_deadline: Option<Instant>,
        cancel: CancellationToken,
    ) -> Result<RunResponse, ResidentWorkerError> {
        self.dispatch_inner(
            request_id,
            args,
            ExecutionBudget::Deadline(deadline),
            cancel,
            work_deadline,
        )
        .await
    }

    /// Unbounded lease-wait dispatch (pre-pool manager gate semantics): the
    /// worker call is bounded only by `exec_timeout` (`None` = unbounded).
    /// Used by the single-worker compatibility facade.
    pub async fn dispatch_unbounded(
        &self,
        request_id: &str,
        args: Vec<String>,
        exec_timeout: Option<Duration>,
    ) -> Result<RunResponse, ResidentWorkerError> {
        self.dispatch_inner(
            request_id,
            args,
            ExecutionBudget::RelativeTimeout(exec_timeout),
            CancellationToken::new(),
            None,
        )
        .await
    }

    /// Shared dispatch body: acquire a lease (queue wait bounded by the
    /// budget's deadline, racing `cancel`), run, settle, release.
    async fn dispatch_inner(
        &self,
        request_id: &str,
        args: Vec<String>,
        budget: ExecutionBudget,
        cancel: CancellationToken,
        work_deadline: Option<Instant>,
    ) -> Result<RunResponse, ResidentWorkerError> {
        if self.core.shutting_down.load(Ordering::Acquire) {
            return Err(shutting_down());
        }
        let queue_deadline = match budget {
            ExecutionBudget::Deadline(deadline) => Some(deadline),
            ExecutionBudget::RelativeTimeout(_) => None,
        };
        let mut lease = self
            .acquire_lease_with_cancellation(queue_deadline, &cancel)
            .await?;
        // Settle on EVERY exit path (cancellation settles via the lease's
        // Drop): run_leased takes the worker out, so leaving without settling
        // would drop a warm worker or skip the retirement record.
        let (result, worker) = self
            .run_leased(&mut lease, request_id, args, budget, &cancel, work_deadline)
            .await;
        self.settle(&mut lease, &result, worker).await;
        lease.release();
        result
    }

    /// Waits for a free slot (bounded by `deadline` when `Some`), racing the
    /// caller's cancellation trigger.
    async fn acquire_lease_with_cancellation(
        &self,
        deadline: Option<Instant>,
        cancel: &CancellationToken,
    ) -> Result<SlotLease, ResidentWorkerError> {
        let core = Arc::clone(&self.core);
        loop {
            // Armed-before-scan invariant: `Notify::notified()` only observes
            // notifications after `enable()`, so a release or replenishment
            // that notifies while we scan is not missed; re-arm each loop.
            let notified = core.wake.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            // Honored before scanning so a shutdown-woken waiter rejects
            // instead of leasing a slot the drain is about to claim.
            if core.shutting_down.load(Ordering::Acquire) {
                return Err(shutting_down());
            }
            // First slot in index order whose lease is immediately available;
            // a leased slot with no worker is replenished in place.
            for (index, slot) in core.slots.iter().enumerate() {
                if slot
                    .busy
                    .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                    .is_err()
                {
                    continue; // Slot is leased by another dispatch.
                }
                // TOCTOU closure: shutting_down may have been set between the
                // entry gate and this CAS; release the slot and wake the
                // shutdown drain instead of spawning or using a worker.
                if core.shutting_down.load(Ordering::SeqCst) {
                    slot.busy.store(false, Ordering::SeqCst);
                    core.wake.notify_waiters();
                    return Err(shutting_down());
                }
                core.active_leases.fetch_add(1, Ordering::AcqRel);
                return Ok(SlotLease {
                    core: Arc::clone(&core),
                    slot_index: index,
                    released: AtomicBool::new(false),
                    worker_taken: false,
                    settled: false,
                });
            }
            // No slot available: honor cancellation/deadline, then wait on
            // the already-armed notification (release or replenishment).
            tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    return Err(ResidentWorkerError::manager_error(
                        "WORKER_CANCELLED",
                        "resident request was cancelled while waiting for a worker slot",
                    ));
                }
                wait = async {
                    match deadline {
                        Some(deadline) if Instant::now() >= deadline => Err(saturated()),
                        Some(deadline) => {
                            let remaining = deadline.saturating_duration_since(Instant::now());
                            match tokio::time::timeout(remaining, notified.as_mut()).await {
                                Ok(()) => Ok(()), // Wakeup: rescan the slots.
                                Err(_elapsed) => Err(saturated()),
                            }
                        }
                        None => {
                            notified.as_mut().await;
                            Ok(())
                        }
                    }
                } => {
                    wait?;
                }
            }
        }
    }

    /// Takes the leased slot's worker (or lazily replenishes it, racing
    /// `cancel`) and runs one request, returning the result with the worker
    /// it consumed for `settle` to put back or retire.
    async fn run_leased(
        &self,
        lease: &mut SlotLease,
        request_id: &str,
        args: Vec<String>,
        budget: ExecutionBudget,
        cancel: &CancellationToken,
        work_deadline: Option<Instant>,
    ) -> (
        Result<RunResponse, ResidentWorkerError>,
        Option<ResidentWorker>,
    ) {
        let slot_index = lease.slot_index;
        let slot = &lease.core.slots[slot_index];
        let worker_id = slot.config.worker_id.clone();
        if work_deadline.is_some_and(|deadline| deadline <= Instant::now()) {
            return (Err(saturated()), None);
        }
        let mut replacement_started = false;

        // Take the worker, or lazily start a replacement in place (racing
        // `cancel`) before the execution deadline is (re)measured.
        let mut worker = match slot.worker.lock().await.take() {
            Some(worker) => worker,
            None => {
                let started = if let Some(deadline) = work_deadline {
                    // The start future owns a spawned child through handshake
                    // interruption and awaited containment. Never drop it under
                    // an outer timeout and release this lease prematurely.
                    ResidentWorker::start_with_work_deadline(
                        slot.config.clone(),
                        Some(deadline),
                        cancel.clone(),
                    )
                    .await
                } else {
                    tokio::select! {
                        biased;
                        _ = cancel.cancelled() => Err(ResidentWorkerError::manager_error(
                            "WORKER_CANCELLED",
                            format!("replacement worker for slot {worker_id} was cancelled before start"),
                        )),
                        started = ResidentWorker::start(slot.config.clone()) => started,
                    }
                };
                match started {
                    Ok(mut worker) => {
                        if work_deadline.is_some_and(|deadline| deadline <= Instant::now()) {
                            let error = worker.retire_expired_startup().await;
                            return (
                                Err(if error.code() == "WORKER_STARTUP_TIMEOUT" {
                                    saturated()
                                } else {
                                    error
                                }),
                                None,
                            );
                        }
                        replacement_started = true;
                        if work_deadline.is_none() {
                            lease.core.replacement_ready(slot_index);
                        }
                        worker
                    }
                    // The dropped start future never stored a worker.
                    Err(error) if error.code() == "WORKER_CANCELLED" => return (Err(error), None),
                    Err(error) if error.code() == "WORKER_STARTUP_TIMEOUT" => {
                        return (Err(saturated()), None)
                    }
                    Err(error)
                        if work_deadline.is_some()
                            && error.code() == "WORKER_TERMINATION_FAILURE" =>
                    {
                        return (Err(error), None)
                    }
                    // Retention on failure: the slot keeps its reason until a
                    // later replacement succeeds.
                    Err(error) => {
                        warn!(worker_id = %worker_id, error = %error, "resident worker slot replacement failed to start");
                        return (
                            Err(ResidentWorkerError::manager_error(
                                "WORKER_REPLACEMENT_FAILURE",
                                format!("replacement worker for slot {worker_id} failed to start"),
                            )),
                            None,
                        );
                    }
                }
            }
        };
        // The slot's worker is now out; a drop before settle records the
        // retirement via the lease's Drop.
        lease.worker_taken = !replacement_started || work_deadline.is_none();

        // Measure only after all lease/replacement awaits.
        let exec_timeout = match budget {
            ExecutionBudget::Deadline(deadline) => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    if replacement_started
                        && work_deadline.is_some_and(|deadline| deadline <= Instant::now())
                    {
                        let error = worker.retire_expired_startup().await;
                        // The replacement is not reusable even if the tiny gap
                        // after a successful handshake exhausted this work.
                        return (
                            Err(if error.code() == "WORKER_STARTUP_TIMEOUT" {
                                saturated()
                            } else {
                                error
                            }),
                            None,
                        );
                    }
                    if replacement_started && work_deadline.is_some() {
                        lease.core.replacement_ready(slot_index);
                        lease.worker_taken = true;
                    }
                    return (Err(saturated()), Some(worker));
                }
                Some(remaining)
            }
            ExecutionBudget::RelativeTimeout(timeout) => timeout,
        };
        if replacement_started && work_deadline.is_some() {
            if work_deadline.is_some_and(|deadline| deadline <= Instant::now()) {
                let error = worker.retire_expired_startup().await;
                return (
                    Err(if error.code() == "WORKER_STARTUP_TIMEOUT" {
                        saturated()
                    } else {
                        error
                    }),
                    None,
                );
            }
            lease.core.replacement_ready(slot_index);
            lease.worker_taken = true;
        }
        let result = match exec_timeout {
            // Forward the caller's cancellation into the worker so an
            // in-flight request is contained (cancel frame, bounded grace,
            // terminate + reap) before the temp directory settles.
            Some(timeout) => {
                worker
                    .execute_with_cancellation(request_id, args, timeout, cancel.clone())
                    .await
            }
            None => worker.execute(request_id, args).await,
        };
        (result, Some(worker))
    }

    /// Puts a healthy worker BACK into its slot, or retires an unhealthy one
    /// via `PoolCore::retire_slot`; runs on every dispatch exit path.
    async fn settle(
        &self,
        lease: &mut SlotLease,
        result: &Result<RunResponse, ResidentWorkerError>,
        worker: Option<ResidentWorker>,
    ) {
        lease.settled = true;
        if !lease.worker_taken && worker.is_none() {
            // Interrupted/failed replacement startup never published a worker.
            // Keep the prior Retired/Absent state and retirement counters.
            return;
        }
        // Replacement-start failure or cancellation: the slot never had the
        // replacement worker and its retired_reason is RETAINED from the
        // original retirement - no new retirement, no re-count.
        if result.as_ref().err().is_some_and(|error| {
            error.code() == "WORKER_REPLACEMENT_FAILURE" || error.code() == "WORKER_CANCELLED"
        }) {
            return;
        }
        // Put-back-iff-healthy: the worker's OWN health flag is authoritative,
        // not the request result - a structured business error fails the
        // request (Err) but leaves the worker healthy, so it must be stored
        // back and the slot stays warm.
        if let Some(worker) = worker.filter(|worker| worker.is_healthy()) {
            let slot = &lease.core.slots[lease.slot_index];
            *slot.worker.lock().await = Some(worker);
            slot.has_worker.store(true, Ordering::Release);
            return;
        }
        // Unhealthy instance (or dropped with a cancelled future): record
        // the retirement; the slot derives `Retired` until a replacement.
        let reason: &'static str = match result.as_ref().err().map(|e| e.code()) {
            Some("WORKER_TIMEOUT") => "WORKER_TIMEOUT",
            Some("WORKER_PROTOCOL_FAILURE") => "WORKER_PROTOCOL_FAILURE",
            Some("WORKER_OUTPUT_LIMIT") => "WORKER_OUTPUT_LIMIT",
            // A cancelled in-flight request settles as Ok(exit_code = -1)
            // after terminate_preserving reaped the worker.
            None if result
                .as_ref()
                .is_ok_and(|response| response.exit_code == -1) =>
            {
                "WORKER_CANCELLED"
            }
            _ => "WORKER_UNHEALTHY",
        };
        lease.core.retire_slot(lease.slot_index, reason, false);
    }

    /// Stops the pool: admission stops first, then each slot waits out its
    /// lease before its worker is shut down.
    pub async fn shutdown(&self) -> Result<(), ResidentWorkerError> {
        self.core.shutting_down.store(true, Ordering::SeqCst);
        self.core.wake.notify_waiters();
        let mut failure = None;
        for slot in &self.core.slots {
            // Armed-before-check drain: enable the wakeup BEFORE reading busy
            // so a release after the check cannot be lost, then wait out the
            // lease so a running request finishes before its worker stops.
            loop {
                let notified = self.core.wake.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if !slot.busy.load(Ordering::SeqCst) {
                    break;
                }
                notified.await;
            }
            let worker = slot.worker.lock().await.take();
            if let Some(worker) = worker {
                slot.has_worker.store(false, Ordering::Release);
                if let Err(error) = worker.shutdown().await {
                    warn!(
                        worker_id = %slot.config.worker_id, error = %error,
                        "resident worker slot shutdown failed"
                    );
                    failure = Some(error);
                }
            }
        }
        self.core.wake.notify_waiters();
        failure.map(Err).unwrap_or(Ok(()))
    }

    /// Health snapshot: sync, lock-free; no lock is held across awaits.
    pub fn health(&self) -> PoolHealth {
        self.core.health()
    }
}

impl fmt::Debug for ResidentWorkerPool {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ResidentWorkerPool")
            .field("capacity", &self.core.capacity)
            .field("generation_id", &self.core.generation_id)
            .field("health", &self.health())
            .finish_non_exhaustive()
    }
}

/// A held slot lease: the per-slot busy flag plus an `Arc` to the shared
/// pool core. The RAII `Drop` keeps release and settlement correct if a
/// dispatch future is dropped externally (e.g. task abort): the taken worker
/// is dropped with the future (its process group is reaped by the
/// `ChildWrapper` drop) and the slot records the retirement.
struct SlotLease {
    core: Arc<PoolCore>,
    slot_index: usize,
    released: AtomicBool,
    /// A worker is currently out of this slot (taken by `run_leased`).
    worker_taken: bool,
    /// The slot was settled by the entry point (put-back or retirement).
    settled: bool,
}

impl SlotLease {
    /// Clears the busy lease exactly once; the notification after the busy
    /// store wakes waiters on EVERY exit path so no queued acquire or
    /// shutdown drain is stranded.
    fn release(&mut self) {
        if self
            .released
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return; // Already released (idempotent).
        }
        self.core.active_leases.fetch_sub(1, Ordering::AcqRel);
        self.core.slots[self.slot_index]
            .busy
            .store(false, Ordering::SeqCst);
        self.core.wake.notify_waiters();
    }
}

impl Drop for SlotLease {
    fn drop(&mut self) {
        // Cancellation containment: a dispatch future dropped mid-run takes
        // the worker with it, so the slot must record the retirement.
        // Idempotency: settled/put-back leases settle nothing here.
        if self.worker_taken && !self.settled {
            self.core
                .retire_slot(self.slot_index, "WORKER_PROTOCOL_FAILURE", true);
        }
        self.release();
    }
}

fn shutting_down() -> ResidentWorkerError {
    ResidentWorkerError::manager_error(
        "WORKER_MANAGER_SHUTTING_DOWN",
        "resident worker pool is shutting down",
    )
}

fn saturated() -> ResidentWorkerError {
    ResidentWorkerError::manager_error(
        WORKER_POOL_SATURATED,
        "no resident worker was ready to execute before the request deadline",
    )
}
