//! Bounded resident worker pool with backpressure and observable slot health.
//!
//! The pool owns a fixed number of slots (capacity is fixed for the process
//! lifetime). Each slot holds at most one `ResidentWorker` behind a per-slot
//! exclusive lease, so requests serialize within one worker and run
//! concurrently across workers. When every slot is leased, a dispatch
//! backpressures: it waits for a lease within the request's own absolute
//! deadline and is rejected with `WORKER_POOL_SATURATED` when the deadline
//! expires while queued (design.md section 5). Slot selection is
//! first-available in slot index order (section 4); retired slots are
//! replenished lazily on the next dispatch (section 6).
//!
//! The pool is `Arc`-shared with interior-mutable slots so concurrent
//! `dispatch` calls run in parallel; the per-slot busy flag (set with a
//! compare-and-swap) is the exclusive lease and bounds concurrency to
//! `capacity` without a pool-wide lock held across awaits.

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

/// Absolute deadline exceeded before execution: waiting for a free slot or
/// starting its replacement consumed the request's remaining budget.
/// Mapped to HTTP 503 by the executor (design.md section 5).
pub const WORKER_POOL_SATURATED: &str = "WORKER_POOL_SATURATED";

enum ExecutionBudget {
    Deadline(Instant),
    RelativeTimeout(Option<Duration>),
}

/// Per-slot state (design.md section 4): a live worker maps to `Idle`/`Busy`,
/// a missing worker with a retained retirement reason maps to `Retired`, and a
/// missing worker with no reason maps to `Absent` (unreachable at runtime under
/// strict fail-fast boot; review observation O1).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SlotState {
    Idle,
    Busy,
    Retired,
    Absent,
}

/// Health view of one slot (design.md section 7). `retired_reason` is `Some`
/// iff the slot is `Retired`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SlotHealth {
    pub worker_id: String,
    pub state: SlotState,
    pub retired_reason: Option<&'static str>,
}

/// Pool health snapshot: per-slot state plus replacement/retirement counters.
/// There is deliberately no pool-wide "last reason" field: the per-slot reason
/// is the single source of truth (design.md section 7).
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct PoolHealth {
    pub capacity: usize,
    pub slots: Vec<SlotHealth>,
    pub replacements: u64,
    pub retires: u64,
}

struct PoolSlot {
    /// Per-slot config, differing from the base only in `worker_id`
    /// (design.md section 4).
    config: ResidentWorkerConfig,
    /// `None` == no live worker stored. The pair (`worker`, `retired_reason`)
    /// is the authoritative state (design.md section 4). A leased-but-running
    /// worker is temporarily taken out, so `busy`/`has_worker` mirror it.
    worker: Mutex<Option<ResidentWorker>>,
    /// Set when the slot's worker was retired; cleared on a successful
    /// replacement start, retained on a replacement start failure (section 6).
    /// A std mutex (sync, no await) so the health snapshot can read it
    /// without blocking; the value is a `Copy` `&'static str`.
    retired_reason: StdMutex<Option<&'static str>>,
    /// The exclusive per-slot lease (design.md section 4): set with a
    /// compare-and-swap by the leaser and cleared by the RAII `SlotLease` on
    /// every exit path. `true` while a lease is held (worker taken out and
    /// executing); also mirrored for the health snapshot.
    busy: AtomicBool,
    /// `true` while the slot owns a live worker (either stored or leased);
    /// mirrored for the lock-free health snapshot.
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

    /// Lock-free state derivation (design.md section 4): a leased slot is
    /// `Busy`; a slot with a live worker is `Idle`; a slot with a retained
    /// retirement reason is `Retired`; otherwise `Absent`.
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

    /// Reads the retained retirement reason; a poisoned lock means a holder
    /// panicked mid-settle, in which case the value is recovered anyway
    /// (it is `Copy` and already written on every settle path).
    fn retired_reason(&self) -> Option<&'static str> {
        *self
            .retired_reason
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// Shared pool state, `Arc`-shared between the pool and the leases it hands
/// out. The lease holds an `Arc` to this core (not a clone of the slots) so it
/// can settle and release its slot from `Drop` without a `&pool` reference,
/// which keeps settlement correct on cancellation and panic.
struct PoolCore {
    slots: Vec<PoolSlot>,
    /// First slot's worker_id, cached at construction (capacity is always
    /// >= 1 by boot validation, so this is the same as slots[0]).
    primary_worker_id: String,
    capacity: usize,
    generation_id: String,
    shutting_down: AtomicBool,
    replacements: AtomicU64,
    retires: AtomicU64,
    /// Wake source for backpressure: notified on every lease release and every
    /// replenishment (design.md section 5 step 3).
    wake: Notify,
    /// Number of leases currently held; kept for observability and future
    /// drain support (shutdown waits per-slot via the busy flags instead).
    active_leases: AtomicU64,
}

impl PoolCore {
    fn slot_health(&self, slot: &PoolSlot) -> SlotHealth {
        let state = slot.state();
        let retired_reason = if state == SlotState::Retired {
            slot.retired_reason()
        } else {
            None
        };
        SlotHealth {
            worker_id: slot.config.worker_id.clone(),
            state,
            retired_reason,
        }
    }

    fn health(&self) -> PoolHealth {
        let slots = self
            .slots
            .iter()
            .map(|slot| self.slot_health(slot))
            .collect();
        PoolHealth {
            capacity: self.capacity,
            slots,
            replacements: self.replacements.load(Ordering::Acquire),
            retires: self.retires.load(Ordering::Acquire),
        }
    }
}

/// The bounded pool. `Arc`-shared by its owner (the resident backend / manager
/// facade); dispatches only touch the shared `PoolCore`, so no pool-wide lock
/// is held across the backpressure `Notify` await (design.md section 5).
pub struct ResidentWorkerPool {
    core: Arc<PoolCore>,
}

impl ResidentWorkerPool {
    /// Builds a pool with one slot per capacity unit without starting them.
    /// Slot `i` gets `worker_id` `worker-1` .. `worker-N` (design.md section 4)
    /// for `capacity > 1`; for `capacity == 1` the base config's `worker_id` is
    /// preserved verbatim so the single-worker compatibility facade reports the
    /// same id to the worker and its callers. Boot starts the slots eagerly; a
    /// request-time start is the lazy replacement path (section 6).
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
                // Capacity is validated at boot (>= 1); the zero-slot case is
                // impossible for any handed-out pool, so fall back to the base
                // config's id rather than indexing slots[0].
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

    /// `true` once `shutdown` has been called. The compatibility facade maps
    /// this to its `ShuttingDown` status before any per-slot state, matching
    /// the pre-pool manager's status ordering.
    pub fn is_shutting_down(&self) -> bool {
        self.core.shutting_down.load(Ordering::Acquire)
    }

    pub fn generation_id(&self) -> &str {
        &self.core.generation_id
    }

    /// The first slot's `worker_id`. The compatibility facade reports it so
    /// existing callers keep the single-worker field value.
    pub fn primary_worker_id(&self) -> &str {
        // Cached at construction (see PoolCore.primary_worker_id).
        &self.core.primary_worker_id
    }

    /// Starts every slot eagerly. Strict fail-fast: the first start failure is
    /// returned and boot fails before any request is admitted (design.md
    /// section 6). Already-started slots are skipped, so the call is idempotent
    /// for the happy path, like the manager's `ensure_started`.
    pub async fn start(&self) -> Result<(), ResidentWorkerError> {
        // Track slots started during THIS call so a failure at slot k shuts
        // down slots 0..k instead of leaking their workers (design.md
        // section 4.3, partial-start cleanup).
        let mut started_slots: Vec<usize> = Vec::new();
        let mut start_error: Option<ResidentWorkerError> = None;
        for (index, slot) in self.core.slots.iter().enumerate() {
            if slot.has_worker.load(Ordering::Acquire) {
                continue;
            }
            let worker_id = slot.config.worker_id.clone();
            match ResidentWorker::start(slot.config.clone()).await {
                Ok(worker) => {
                    *slot.worker.lock().await = Some(worker);
                    slot.has_worker.store(true, Ordering::Release);
                    started_slots.push(index);
                }
                Err(error) => {
                    warn!(
                        worker_id = %worker_id,
                        error = %error,
                        "resident worker slot failed to start"
                    );
                    start_error = Some(ResidentWorkerError::manager_error(
                        "WORKER_SPAWN_FAILURE",
                        format!("slot {worker_id}: {error}"),
                    ));
                    break;
                }
            }
        }
        if let Some(error) = start_error {
            for index in started_slots {
                let slot = &self.core.slots[index];
                let worker = slot.worker.lock().await.take();
                slot.has_worker.store(false, Ordering::Release);
                if let Some(worker) = worker {
                    if let Err(shutdown_error) = worker.shutdown().await {
                        warn!(
                            worker_id = %slot.config.worker_id,
                            error = %shutdown_error,
                            "resident worker slot shutdown failed during partial-start cleanup"
                        );
                    }
                }
            }
            return Err(error);
        }
        self.core.wake.notify_waiters();
        Ok(())
    }

    /// Dispatches one admitted request against an absolute deadline
    /// (`deadline` = request-start `Instant` + timeout). Queue and replacement
    /// time count against it: the worker's bounded `execute_with_timeout`
    /// receives only the remaining duration (design.md section 5; observation
    /// O2 - remaining duration, not the full timeout).
    pub async fn dispatch(
        &self,
        request_id: &str,
        args: Vec<String>,
        deadline: Instant,
    ) -> Result<RunResponse, ResidentWorkerError> {
        self.dispatch_with_cancellation(request_id, args, deadline, CancellationToken::new())
            .await
    }

    /// Dispatches one admitted request with a caller-owned cancellation
    /// trigger (design.md section 4.4): cancellation while queued aborts the
    /// lease wait with `WORKER_CANCELLED`; cancellation during execution is
    /// forwarded into `ResidentWorker::execute_with_cancellation` so the
    /// worker process tree is terminated and reaped BEFORE the lease releases
    /// and the request temp directory settles.
    pub async fn dispatch_with_cancellation(
        &self,
        request_id: &str,
        args: Vec<String>,
        deadline: Instant,
        cancel: CancellationToken,
    ) -> Result<RunResponse, ResidentWorkerError> {
        self.ensure_accepting()?;
        let mut lease = self
            .acquire_lease_with_cancellation(Some(deadline), &cancel)
            .await?;
        // Settle on EVERY exit path (success, error, and cancellation via the
        // lease's Drop): run_leased takes the worker out, so leaving the
        // entry point without settling would drop a warm worker or skip the
        // retirement record.
        let (result, worker) = self
            .run_leased(
                &mut lease,
                request_id,
                args,
                ExecutionBudget::Deadline(deadline),
                &cancel,
            )
            .await;
        self.settle(&mut lease, &result, worker).await;
        lease.release();
        result
    }

    /// Unbounded lease-wait dispatch: waits for a slot without a deadline
    /// bound (pre-pool manager gate semantics, design.md section 8) and runs
    /// the worker bounded by `exec_timeout`. `None` means the worker call is
    /// not additionally bounded by this entry point. Used by the single-worker
    /// compatibility facade so its `execute`/`execute_with_timeout` keep their
    /// pre-pool semantics.
    pub async fn dispatch_unbounded(
        &self,
        request_id: &str,
        args: Vec<String>,
        exec_timeout: Option<Duration>,
    ) -> Result<RunResponse, ResidentWorkerError> {
        self.ensure_accepting()?;
        let cancel = CancellationToken::new();
        let mut lease = self.acquire_lease_with_cancellation(None, &cancel).await?;
        let (result, worker) = self
            .run_leased(
                &mut lease,
                request_id,
                args,
                ExecutionBudget::RelativeTimeout(exec_timeout),
                &cancel,
            )
            .await;
        self.settle(&mut lease, &result, worker).await;
        lease.release();
        result
    }

    /// Waits for a free slot, bounded by the request's absolute deadline
    /// (design.md section 5 step 3), unbounded when `deadline` is `None`, and
    /// racing the caller's cancellation trigger. Wait-loop shape: the
    /// `notified()` future is created AND enabled before scanning (design.md
    /// section 4.3 armed-before-scan invariant), slots are scanned, and when
    /// none can be leased the dispatch awaits the already-armed notification;
    /// the loop re-arms before rescanning so a wakeup between scan and await
    /// cannot be missed (a `notify_waiters` after `enable()` is always
    /// observed by the awaiting poll).
    async fn acquire_lease_with_cancellation(
        &self,
        deadline: Option<Instant>,
        cancel: &CancellationToken,
    ) -> Result<SlotLease, ResidentWorkerError> {
        let core = Arc::clone(&self.core);
        loop {
            // Arm before scanning (section 4.3): `Notify::notified()` only
            // observes a notification that happens after `enable()`, so a
            // release or replenishment that notifies while we scan is not
            // missed by the awaited poll.
            let notified = core.wake.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            // Honored before scanning so a waiter woken by shutdown's
            // notify_waiters() rejects immediately instead of leasing a slot
            // that the drain is about to claim (design.md section 4.3).
            if core.shutting_down.load(Ordering::Acquire) {
                return Err(ResidentWorkerError::manager_error(
                    "WORKER_MANAGER_SHUTTING_DOWN",
                    "resident worker pool is shutting down",
                ));
            }
            // First slot in index order whose lease is immediately available
            // (design.md section 4: deterministic first-available-in-index-
            // order). The busy flag is the exclusive lease. Any slot (live,
            // retired, or absent) may be leased; a leased slot with no worker
            // is replenished in place (section 6).
            for (index, slot) in core.slots.iter().enumerate() {
                if slot
                    .busy
                    .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                    .is_err()
                {
                    continue; // Slot is leased by another dispatch.
                }
                // TOCTOU closure (section 4.3): shutting_down may have been
                // set between the entry gate and this CAS. Release the slot
                // and wake the shutdown drain instead of spawning or using a
                // worker.
                if core.shutting_down.load(Ordering::SeqCst) {
                    slot.busy.store(false, Ordering::SeqCst);
                    core.wake.notify_waiters();
                    return Err(ResidentWorkerError::manager_error(
                        "WORKER_MANAGER_SHUTTING_DOWN",
                        "resident worker pool is shutting down",
                    ));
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
            // No immediately-available slot: honor cancellation and the
            // deadline, then wait for a wakeup (lease release or replenishment)
            // on the already-armed notification.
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

    /// Takes the leased slot's worker (or lazily replenishes it) and runs one
    /// request. Returns the run result together with the worker it consumed:
    /// the healthy worker must be handed to `settle`, which stores it BACK
    /// into the slot (put-back-iff-healthy, design.md section 4); an unhealthy
    /// worker is dropped by `settle` after the retirement record. The worker
    /// is never dropped on this path so a warm instance survives the request.
    async fn run_leased(
        &self,
        lease: &mut SlotLease,
        request_id: &str,
        args: Vec<String>,
        budget: ExecutionBudget,
        cancel: &CancellationToken,
    ) -> (
        Result<RunResponse, ResidentWorkerError>,
        Option<ResidentWorker>,
    ) {
        let slot_index = lease.slot_index;
        let slot = &lease.core.slots[slot_index];
        let worker_id = slot.config.worker_id.clone();

        // Take the worker, or lazily start a replacement in place before the
        // execution deadline is (re)measured (design.md section 6). The start
        // races the caller's cancellation trigger (design.md section 4.4): a
        // cancelled request must not wait out a full worker handshake.
        let mut worker = match slot.worker.lock().await.take() {
            Some(worker) => worker,
            None => {
                let started = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => Err(ResidentWorkerError::manager_error(
                        "WORKER_CANCELLED",
                        format!(
                            "replacement worker for slot {worker_id} was cancelled before start"
                        ),
                    )),
                    started = ResidentWorker::start(slot.config.clone()) => started,
                };
                match started {
                    Ok(worker) => {
                        slot.has_worker.store(true, Ordering::Release);
                        *slot
                            .retired_reason
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
                        lease.core.replacements.fetch_add(1, Ordering::AcqRel);
                        lease.core.wake.notify_waiters();
                        worker
                    }
                    Err(error) if error.code() == "WORKER_CANCELLED" => {
                        // The dropped start future never stored a worker; the
                        // lease's release wakes waiters without leaking it.
                        return (Err(error), None);
                    }
                    Err(error) => {
                        // Retention on failure: the slot keeps its reason until a
                        // later replacement succeeds (design.md section 6).
                        warn!(
                            worker_id = %worker_id,
                            error = %error,
                            "resident worker slot replacement failed to start"
                        );
                        let err = ResidentWorkerError::manager_error(
                            "WORKER_REPLACEMENT_FAILURE",
                            format!("replacement worker for slot {worker_id} failed to start"),
                        );
                        return (Err(err), None);
                    }
                }
            }
        };
        // From here the slot's worker is out of the slot; if this lease is
        // dropped before settle (cancellation), the lease's Drop records the
        // retirement (see SlotLease::drop).
        lease.worker_taken = true;

        // Measure only after all lease/replacement awaits, immediately before
        // execution. The compatibility path retains its relative timeout.
        let exec_timeout = match budget {
            ExecutionBudget::Deadline(deadline) => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return (Err(saturated()), Some(worker));
                }
                Some(remaining)
            }
            ExecutionBudget::RelativeTimeout(timeout) => timeout,
        };
        let result = match exec_timeout {
            Some(timeout) => {
                // Forward the caller's cancellation into the worker so an
                // in-flight request is contained (cancel frame, bounded
                // grace, terminate + reap) BEFORE the lease releases and the
                // temp directory settles (design.md section 4.4).
                worker
                    .execute_with_cancellation(request_id, args, timeout, cancel.clone())
                    .await
            }
            None => worker.execute(request_id, args).await,
        };
        (result, Some(worker))
    }

    /// Puts a healthy worker BACK into its slot, or retires an unhealthy one:
    /// drop the worker, set the slot's `retired_reason`, increment `retires`,
    /// and log a structured line (never with request arguments, headers,
    /// cookies, or URLs) (design.md section 6/7). Runs on every exit path of
    /// the dispatch entry points (see `dispatch`).
    async fn settle(
        &self,
        lease: &mut SlotLease,
        result: &Result<RunResponse, ResidentWorkerError>,
        worker: Option<ResidentWorker>,
    ) {
        lease.settled = true;
        let slot = &lease.core.slots[lease.slot_index];
        // Replacement-start failure (section 6): the slot never had the
        // replacement worker, its stored worker is still None, and its
        // retired_reason is RETAINED from the original retirement - no new
        // retirement is recorded here (and retires is not re-counted). A
        // cancelled replacement start (section 4.4) leaves the slot in the
        // same untouched shape: nothing was started, nothing to put back.
        if result.as_ref().err().is_some_and(|error| {
            error.code() == "WORKER_REPLACEMENT_FAILURE" || error.code() == "WORKER_CANCELLED"
        }) {
            return;
        }
        // Put-back-iff-healthy (pre-pool manager semantics): the worker's
        // OWN health flag is authoritative, not the request result - a
        // structured business error fails the request (Err) but leaves the
        // worker healthy, so it must be stored back and the slot stays warm.
        if let Some(worker) = worker.filter(|worker| worker.is_healthy()) {
            *slot.worker.lock().await = Some(worker);
            slot.has_worker.store(true, Ordering::Release);
            return;
        }
        // Unhealthy instance (or the worker was already dropped with a
        // cancelled future): record the retirement so the slot derives
        // `Retired` until a replacement clears the reason (design.md
        // section 4/6).
        let reason: &'static str = match result.as_ref().err().map(|e| e.code()) {
            Some("WORKER_TIMEOUT") => "WORKER_TIMEOUT",
            Some("WORKER_PROTOCOL_FAILURE") => "WORKER_PROTOCOL_FAILURE",
            Some("WORKER_OUTPUT_LIMIT") => "WORKER_OUTPUT_LIMIT",
            // A cancelled in-flight request settles as Ok(exit_code = -1)
            // after terminate_preserving reaped the worker (design.md
            // section 4.4): record the cancellation reason.
            None if result
                .as_ref()
                .is_ok_and(|response| response.exit_code == -1) =>
            {
                "WORKER_CANCELLED"
            }
            _ => "WORKER_UNHEALTHY",
        };
        self.retire_slot(lease, reason);
    }

    /// Records a slot retirement: retained reason, no live worker, `retires`
    /// counter, structured log line.
    fn retire_slot(&self, lease: &SlotLease, reason: &'static str) {
        let slot = &lease.core.slots[lease.slot_index];
        *slot
            .retired_reason
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(reason);
        slot.has_worker.store(false, Ordering::Release);
        lease.core.retires.fetch_add(1, Ordering::AcqRel);
        warn!(
            worker_id = %slot.config.worker_id,
            retired_reason = reason,
            "resident worker slot retired"
        );
    }

    fn ensure_accepting(&self) -> Result<(), ResidentWorkerError> {
        if self.core.shutting_down.load(Ordering::Acquire) {
            return Err(ResidentWorkerError::manager_error(
                "WORKER_MANAGER_SHUTTING_DOWN",
                "resident worker pool is shutting down",
            ));
        }
        Ok(())
    }

    /// Stops the pool: admission stops first, then each slot waits out its
    /// lease before shutting down its worker (the manager's single-gate
    /// shutdown, repeated per slot). The shutting-down store precedes the
    /// immediate `notify_waiters()` so every task queued in
    /// `acquire_lease_with_cancellation` wakes at once and observes
    /// `shutting_down == true` (design.md section 4.3).
    pub async fn shutdown(&self) -> Result<(), ResidentWorkerError> {
        self.core.shutting_down.store(true, Ordering::SeqCst);
        self.core.wake.notify_waiters();
        let mut failure = None;
        for slot in &self.core.slots {
            // Armed-before-check drain (design.md section 4.3): enable the
            // wakeup BEFORE reading busy so a release that happens after the
            // check cannot be lost, then wait out the slot's lease so a
            // running request finishes before its worker is stopped.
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
            let worker_id = slot.config.worker_id.clone();
            if let Some(worker) = worker {
                slot.has_worker.store(false, Ordering::Release);
                if let Err(error) = worker.shutdown().await {
                    warn!(
                        worker_id = %worker_id,
                        error = %error,
                        "resident worker slot shutdown failed"
                    );
                    failure = Some(error);
                }
            }
        }
        self.core.wake.notify_waiters();
        failure.map(Err).unwrap_or(Ok(()))
    }

    /// Health snapshot: per-slot state and retirement reason derived from the
    /// slot pair, plus the replacement/retirement counters (design.md 7).
    /// Sync, lock-free read of atomics plus brief std-mutex reads; no lock is
    /// held across awaits.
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

/// A held slot lease: the per-slot busy flag (set in `acquire_lease`) plus an
/// `Arc` to the shared pool core. Held for the whole request (through
/// replenishment, execution, and settlement) so the slot is exclusively owned,
/// exactly as the manager's global gate was (design.md 4). `release` is called
/// by the dispatch entry points after settlement; the RAII `Drop` keeps the
/// release correct if an entry point is cancelled or panics before it.
///
/// Cancellation contract (design.md section 4.4): in-flight requests are
/// cancelled cooperatively through `execute_with_cancellation`, which
/// terminates and reaps the worker BEFORE settle removes the request temp
/// directory. This `Drop` remains the fallback for a dispatch future dropped
/// by an external owner (e.g. a task abort): the taken worker is dropped with
/// the future (its process group is reaped by the `ChildWrapper` drop) and
/// the slot records the retirement with `WORKER_PROTOCOL_FAILURE` (the
/// section 6 reason vocabulary has no cancellation code; from the slot's
/// view the worker stopped speaking protocol mid-request).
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
    /// Clears the per-slot busy lease (exactly once); the dispatch entry
    /// points send the backpressure notification after this release so a
    /// woken waiter's rescan sees a free slot (design.md section 5 step 3).
    fn release(&mut self) {
        self.release_inner();
    }

    fn release_inner(&self) {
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
        // Wake waiters on EVERY exit path (design.md section 4.3): normal
        // completion, error exit, cancellation, and panic drop all reach this
        // release, so the notification after the busy store cannot strand a
        // queued acquire or a shutdown drain.
        self.core.wake.notify_waiters();
    }
}

impl Drop for SlotLease {
    fn drop(&mut self) {
        // Cancellation contract (documented deviation; design.md section 4/6):
        // if the dispatch future is dropped mid-run, the taken worker is
        // dropped with it (the ChildWrapper drop reaps the process group) and
        // the slot must record the retirement. The section 6 reason vocabulary
        // has no cancellation code, so the slot is retired with
        // WORKER_PROTOCOL_FAILURE: from the slot's view the worker stopped
        // speaking protocol mid-request, which is exactly what the process
        // reaping observes. Idempotency: the entry points mark settled
        // before settling, and the healthy put-back stores the worker back,
        // so a normal drop settles nothing.
        if self.worker_taken && !self.settled {
            let slot = &self.core.slots[self.slot_index];
            *slot
                .retired_reason
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some("WORKER_PROTOCOL_FAILURE");
            slot.has_worker.store(false, Ordering::Release);
            self.core.retires.fetch_add(1, Ordering::AcqRel);
            warn!(
                worker_id = %slot.config.worker_id,
                retired_reason = "WORKER_PROTOCOL_FAILURE",
                cancelled = true,
                "resident worker slot retired (dispatch cancelled mid-run)"
            );
        }
        self.release_inner();
    }
}

fn saturated() -> ResidentWorkerError {
    ResidentWorkerError::manager_error(
        WORKER_POOL_SATURATED,
        "no resident worker was ready to execute before the request deadline",
    )
}
