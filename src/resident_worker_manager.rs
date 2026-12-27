//! Compatibility facade over the bounded worker pool: `ResidentWorkerManager`
//! is a pool of capacity 1. Public API and `ResidentWorkerManagerStatus`
//! semantics are identical to the pre-pool manager; facade entry points keep
//! the pre-pool unbounded dispatch wait (deadline clamping stays in the
//! executor).

use tokio::time::{Duration, Instant};

use crate::{
    models::RunResponse,
    resident_worker::{ResidentWorkerConfig, ResidentWorkerError},
    resident_worker_pool::{ResidentWorkerPool, SlotState},
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ResidentWorkerManagerStatus {
    Ready,
    Empty,
    Busy,
    ShuttingDown,
}

pub struct ResidentWorkerManager {
    pool: ResidentWorkerPool,
}

impl ResidentWorkerManager {
    /// Capacity-1 manager without starting its worker: the backend starts it
    /// at boot so a bad configuration fails before any request is admitted.
    pub fn for_config(config: ResidentWorkerConfig) -> Self {
        Self::for_pool_size(config, 1)
    }

    /// Facade over a pool of `capacity` slots.
    pub fn for_pool_size(config: ResidentWorkerConfig, capacity: usize) -> Self {
        Self {
            pool: ResidentWorkerPool::for_config(&config, capacity),
        }
    }

    /// The underlying pool; the backend dispatches against it directly.
    pub fn pool(&self) -> &ResidentWorkerPool {
        &self.pool
    }

    /// Idempotent start. A clean startup failure can be retried; uncertain
    /// process cleanup permanently closes this pool and remains visible to
    /// shutdown callers. Dropping this wait requests tracked cancellation.
    pub async fn ensure_started(&self) -> Result<(), ResidentWorkerError> {
        self.pool.start().await
    }

    pub fn generation_id(&self) -> &str {
        self.pool.generation_id()
    }

    pub fn worker_id(&self) -> &str {
        self.pool.primary_worker_id()
    }

    pub async fn start(config: ResidentWorkerConfig) -> Result<Self, ResidentWorkerError> {
        let manager = Self::for_config(config);
        manager.pool.start().await?;
        Ok(manager)
    }

    pub async fn execute(
        &self,
        request_id: &str,
        args: Vec<String>,
    ) -> Result<RunResponse, ResidentWorkerError> {
        self.pool.dispatch_unbounded(request_id, args, None).await
    }

    pub async fn execute_with_timeout(
        &self,
        request_id: &str,
        args: Vec<String>,
        duration: Duration,
    ) -> Result<RunResponse, ResidentWorkerError> {
        self.pool
            .dispatch_unbounded(request_id, args, Some(duration))
            .await
    }

    /// Shutting-down wins over per-slot state, matching the pre-pool manager.
    pub async fn status(&self) -> ResidentWorkerManagerStatus {
        if self.pool.is_shutting_down() {
            return ResidentWorkerManagerStatus::ShuttingDown;
        }
        match self.pool.health().slots[0].state {
            SlotState::Busy => ResidentWorkerManagerStatus::Busy,
            SlotState::Idle => ResidentWorkerManagerStatus::Ready,
            SlotState::Retired | SlotState::Absent => ResidentWorkerManagerStatus::Empty,
        }
    }

    pub async fn shutdown(&self) -> Result<(), ResidentWorkerError> {
        self.pool.shutdown().await
    }

    /// Test-only bounded, absolute-deadline dispatch against the pool.
    #[doc(hidden)]
    pub async fn dispatch_for_test(
        &self,
        request_id: &str,
        args: Vec<String>,
        deadline: Instant,
    ) -> Result<RunResponse, ResidentWorkerError> {
        self.pool.dispatch(request_id, args, deadline).await
    }
}
