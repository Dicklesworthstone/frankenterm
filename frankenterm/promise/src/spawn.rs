use anyhow::{anyhow, Result};
use async_executor::Executor;
use flume::bounded;
#[cfg(test)]
use flume::unbounded;
use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::num::{NonZeroU64, NonZeroUsize};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Weak};
use std::task::{Context, Poll};
use std::thread::ThreadId;
use std::time::{Duration, Instant};
use thiserror::Error;

pub use async_task::{Runnable, Task};
pub type SpawnFunc = Box<dyn FnOnce() + Send>;
#[cfg(any(test, feature = "test-support"))]
pub type ScheduleFunc = Box<dyn Fn(Runnable) + Send + Sync + 'static>;
#[cfg(any(test, feature = "test-support"))]
type SharedScheduleFunc = Arc<dyn Fn(Runnable) + Send + Sync + 'static>;
pub type MainThreadBoundScheduleFunc = Box<
    dyn Fn(Runnable, MainThreadAdmissionReceipt) -> MainThreadEnqueueReceipt
        + Send
        + Sync
        + 'static,
>;
type SharedMainThreadBoundScheduleFunc = Arc<
    dyn Fn(Runnable, MainThreadAdmissionReceipt) -> MainThreadEnqueueReceipt
        + Send
        + Sync
        + 'static,
>;

/// Semantic service lane for work admitted to the process main-thread
/// scheduler.
///
/// Correctness-critical input and topology work may consume the capacity held
/// in reserve for overload recovery. Other work is constrained to the general
/// pool even while that reserve is idle, so a paint or background flood cannot
/// make the application unable to process input, close, or topology work.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MainThreadServiceClass {
    Input,
    Topology,
    Interactive,
    Render,
    Background,
}

impl MainThreadServiceClass {
    fn is_correctness_critical(self) -> bool {
        matches!(self, Self::Input | Self::Topology)
    }
}

/// Finite task-lifetime limits for one exact main-thread scheduler generation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MainThreadAdmissionLimits {
    task_capacity: NonZeroUsize,
    estimated_byte_capacity: NonZeroUsize,
    reserved_critical_tasks: usize,
    reserved_critical_estimated_bytes: usize,
}

impl MainThreadAdmissionLimits {
    pub fn new(
        task_capacity: usize,
        estimated_byte_capacity: usize,
        reserved_critical_tasks: usize,
        reserved_critical_estimated_bytes: usize,
    ) -> std::result::Result<Self, MainThreadAdmissionConfigError> {
        let Some(task_capacity) = NonZeroUsize::new(task_capacity) else {
            return Err(MainThreadAdmissionConfigError::ZeroTaskCapacity);
        };
        let Some(estimated_byte_capacity) = NonZeroUsize::new(estimated_byte_capacity) else {
            return Err(MainThreadAdmissionConfigError::ZeroEstimatedByteCapacity);
        };
        if reserved_critical_tasks > task_capacity.get() {
            return Err(MainThreadAdmissionConfigError::TaskReserveExceedsCapacity {
                reserve: reserved_critical_tasks,
                capacity: task_capacity.get(),
            });
        }
        if reserved_critical_estimated_bytes > estimated_byte_capacity.get() {
            return Err(
                MainThreadAdmissionConfigError::EstimatedByteReserveExceedsCapacity {
                    reserve: reserved_critical_estimated_bytes,
                    capacity: estimated_byte_capacity.get(),
                },
            );
        }
        Ok(Self {
            task_capacity,
            estimated_byte_capacity,
            reserved_critical_tasks,
            reserved_critical_estimated_bytes,
        })
    }

    #[must_use]
    pub fn task_capacity(self) -> usize {
        self.task_capacity.get()
    }

    #[must_use]
    pub fn estimated_byte_capacity(self) -> usize {
        self.estimated_byte_capacity.get()
    }

    #[must_use]
    pub fn reserved_critical_tasks(self) -> usize {
        self.reserved_critical_tasks
    }

    #[must_use]
    pub fn reserved_critical_estimated_bytes(self) -> usize {
        self.reserved_critical_estimated_bytes
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum MainThreadAdmissionConfigError {
    #[error("main-thread scheduler task capacity must be nonzero")]
    ZeroTaskCapacity,
    #[error("main-thread scheduler estimated-byte capacity must be nonzero")]
    ZeroEstimatedByteCapacity,
    #[error("critical task reserve {reserve} exceeds task capacity {capacity}")]
    TaskReserveExceedsCapacity { reserve: usize, capacity: usize },
    #[error("critical estimated-byte reserve {reserve} exceeds byte capacity {capacity}")]
    EstimatedByteReserveExceedsCapacity { reserve: usize, capacity: usize },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MainThreadSchedulerIdentity {
    pub queue_id: NonZeroU64,
    pub scheduler_generation: NonZeroU64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[error("main-thread scheduler identity authority is exhausted")]
pub struct MainThreadSchedulerIdentityExhausted;

#[derive(Debug)]
struct MainThreadSchedulerIdentityState {
    next_queue_id: Option<NonZeroU64>,
    next_scheduler_generation: Option<NonZeroU64>,
}

/// Checked nonwrapping authority for scheduler queue/generation identities.
///
/// The pair is reserved under one mutex so exhaustion of either sequence is
/// mutation-free: callers never receive half of an identity and a numeric
/// successor can never alias an older scheduler generation.
#[derive(Debug)]
pub struct MainThreadSchedulerIdentityAuthority {
    state: Mutex<MainThreadSchedulerIdentityState>,
}

impl MainThreadSchedulerIdentityAuthority {
    #[must_use]
    pub fn new(first_queue_id: NonZeroU64, first_scheduler_generation: NonZeroU64) -> Self {
        Self {
            state: Mutex::new(MainThreadSchedulerIdentityState {
                next_queue_id: Some(first_queue_id),
                next_scheduler_generation: Some(first_scheduler_generation),
            }),
        }
    }

    pub fn try_allocate(
        &self,
    ) -> std::result::Result<MainThreadSchedulerIdentity, MainThreadSchedulerIdentityExhausted>
    {
        let mut state = lock_or_recover(&self.state);
        let (Some(queue_id), Some(scheduler_generation)) =
            (state.next_queue_id, state.next_scheduler_generation)
        else {
            return Err(MainThreadSchedulerIdentityExhausted);
        };
        state.next_queue_id = queue_id.get().checked_add(1).and_then(NonZeroU64::new);
        state.next_scheduler_generation = scheduler_generation
            .get()
            .checked_add(1)
            .and_then(NonZeroU64::new);
        Ok(MainThreadSchedulerIdentity {
            queue_id,
            scheduler_generation,
        })
    }
}

/// Callback-free accounting state observed at one admission linearization.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MainThreadAdmissionSnapshot {
    pub active_tasks: usize,
    pub active_estimated_bytes: usize,
    pub active_general_tasks: usize,
    pub active_general_estimated_bytes: usize,
    pub task_capacity: usize,
    pub estimated_byte_capacity: usize,
    pub retired: bool,
}

/// Exact task-lifetime admission receipt. Queue implementations add enqueue
/// depth and age at the later runnable-enqueue boundary; those values are not
/// fabricated from the number of live task permits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MainThreadAdmissionReceipt {
    pub queue_id: NonZeroU64,
    pub scheduler_generation: NonZeroU64,
    pub task_ticket: NonZeroU64,
    pub service_class: MainThreadServiceClass,
    pub estimated_bytes: NonZeroUsize,
    pub admitted_at: Instant,
    pub snapshot_after_admission: MainThreadAdmissionSnapshot,
}

/// Callback-free state of one exact runnable queue after an enqueue or
/// rejection linearizes.
///
/// This is deliberately separate from [`MainThreadAdmissionSnapshot`]. A live
/// task may be polling rather than queued, and a self-wake does not acquire a
/// second task permit, so task-lifetime counts cannot truthfully stand in for
/// runnable depth or oldest queue age.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MainThreadQueueSnapshot {
    pub depth: usize,
    pub capacity: usize,
    pub estimated_bytes: usize,
    pub estimated_byte_capacity: usize,
    pub oldest_enqueued_at: Option<Instant>,
    pub retired: bool,
}

impl MainThreadQueueSnapshot {
    pub fn new(
        depth: usize,
        capacity: usize,
        estimated_bytes: usize,
        estimated_byte_capacity: usize,
        oldest_enqueued_at: Option<Instant>,
        retired: bool,
    ) -> std::result::Result<Self, MainThreadQueueSnapshotError> {
        if capacity == 0 {
            return Err(MainThreadQueueSnapshotError::ZeroCapacity);
        }
        if estimated_byte_capacity == 0 {
            return Err(MainThreadQueueSnapshotError::ZeroEstimatedByteCapacity);
        }
        if depth > capacity {
            return Err(MainThreadQueueSnapshotError::DepthExceedsCapacity { depth, capacity });
        }
        if estimated_bytes > estimated_byte_capacity {
            return Err(MainThreadQueueSnapshotError::EstimatedBytesExceedCapacity {
                estimated_bytes,
                capacity: estimated_byte_capacity,
            });
        }
        if depth == 0 && oldest_enqueued_at.is_some() {
            return Err(MainThreadQueueSnapshotError::OldestPresentForEmptyQueue);
        }
        if depth > 0 && oldest_enqueued_at.is_none() {
            return Err(MainThreadQueueSnapshotError::OldestMissingForNonemptyQueue);
        }
        Ok(Self {
            depth,
            capacity,
            estimated_bytes,
            estimated_byte_capacity,
            oldest_enqueued_at,
            retired,
        })
    }

    #[must_use]
    pub fn oldest_age_at(self, observed_at: Instant) -> Option<Duration> {
        self.oldest_enqueued_at
            .map(|enqueued_at| observed_at.saturating_duration_since(enqueued_at))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum MainThreadQueueSnapshotError {
    #[error("main-thread runnable queue capacity must be nonzero")]
    ZeroCapacity,
    #[error("main-thread runnable queue estimated-byte capacity must be nonzero")]
    ZeroEstimatedByteCapacity,
    #[error("main-thread runnable depth {depth} exceeds capacity {capacity}")]
    DepthExceedsCapacity { depth: usize, capacity: usize },
    #[error("main-thread runnable estimated bytes {estimated_bytes} exceed capacity {capacity}")]
    EstimatedBytesExceedCapacity {
        estimated_bytes: usize,
        capacity: usize,
    },
    #[error("an empty main-thread runnable queue cannot have an oldest enqueue time")]
    OldestPresentForEmptyQueue,
    #[error("a nonempty main-thread runnable queue must have an oldest enqueue time")]
    OldestMissingForNonemptyQueue,
}

/// Exact evidence from placing one admitted task's sole runnable on its bound
/// scheduler generation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MainThreadEnqueueReceipt {
    pub queue_id: NonZeroU64,
    pub scheduler_generation: NonZeroU64,
    pub task_ticket: NonZeroU64,
    pub enqueued_at: Instant,
    pub snapshot_after_enqueue: MainThreadQueueSnapshot,
}

/// Exact-generation authority for replacing pending coalescible work.
///
/// Queue implementations may return `Coalesced` only when both values match
/// the pending work they supersede. Numeric work keys alone are insufficient
/// because a key may be reused after a scheduler replacement.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct MainThreadCoalescingKey {
    pub scheduler_generation: NonZeroU64,
    pub work_generation: NonZeroU64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MainThreadCoalescedReceipt {
    pub queue_id: NonZeroU64,
    pub key: MainThreadCoalescingKey,
    pub superseded_task_ticket: NonZeroU64,
    pub coalesced_at: Instant,
    pub snapshot_after_coalescing: MainThreadQueueSnapshot,
}

/// Callback-free evidence for a failed initial task admission.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MainThreadAdmissionRejection {
    pub queue_id: NonZeroU64,
    pub scheduler_generation: NonZeroU64,
    pub service_class: MainThreadServiceClass,
    pub requested_estimated_bytes: usize,
    pub rejected_at: Instant,
    pub snapshot: MainThreadAdmissionSnapshot,
}

/// One-shot producer-visible result for initial main-thread task admission.
///
/// Only `Admitted` owns a task-lifetime permit. `Coalesced` proves that exact
/// same-generation pending work now represents the request. Every other
/// outcome is terminal for this attempt and must be handled explicitly by the
/// producer; it must never create a `Task` whose first runnable can be lost.
#[derive(Debug)]
#[must_use = "main-thread admission outcomes must be handled explicitly"]
pub enum MainThreadAdmissionOutcome {
    Admitted(MainThreadTaskPermit),
    Coalesced(MainThreadCoalescedReceipt),
    RetryableFull(MainThreadAdmissionRejection),
    RetiredGeneration(MainThreadAdmissionRejection),
    InvalidSize(MainThreadAdmissionRejection),
    AuthorityExhausted(MainThreadAdmissionRejection),
}

#[derive(Debug)]
#[must_use = "spawn outcomes must be handled so overload cannot orphan a task"]
pub enum MainThreadSpawnOutcome<R> {
    Spawned(MainThreadSpawnedTask<R>),
    Coalesced(MainThreadCoalescedReceipt),
    RetryableFull(MainThreadAdmissionRejection),
    RetiredGeneration(MainThreadAdmissionRejection),
    InvalidSize(MainThreadAdmissionRejection),
    AuthorityExhausted(MainThreadAdmissionRejection),
    SchedulerUnavailable,
}

#[derive(Debug)]
#[must_use = "the spawned task must be awaited, detached, or explicitly dropped"]
pub struct MainThreadSpawnedTask<R> {
    task: Task<R>,
    admission: MainThreadAdmissionReceipt,
    initial_enqueue: MainThreadEnqueueReceipt,
}

#[derive(Debug)]
#[must_use = "reservation outcomes must be handled before constructing task state"]
pub enum MainThreadReservationOutcome {
    Reserved(MainThreadSpawnReservation),
    Coalesced(MainThreadCoalescedReceipt),
    RetryableFull(MainThreadAdmissionRejection),
    RetiredGeneration(MainThreadAdmissionRejection),
    InvalidSize(MainThreadAdmissionRejection),
    AuthorityExhausted(MainThreadAdmissionRejection),
    SchedulerUnavailable,
}

#[derive(Debug)]
#[must_use = "a reservation must be used to spawn or dropped to release capacity"]
pub struct MainThreadSpawnReservation {
    binding: Arc<MainThreadSchedulerBinding>,
    permit: MainThreadTaskPermit,
    high_priority: bool,
}

impl MainThreadSpawnReservation {
    #[must_use]
    pub fn admission_receipt(&self) -> MainThreadAdmissionReceipt {
        self.permit.receipt()
    }

    pub fn spawn<F, R>(self, future: F) -> MainThreadSpawnedTask<R>
    where
        F: Future<Output = R> + Send + 'static,
        R: Send + 'static,
    {
        admitted_send_task(self.binding, self.permit, future, self.high_priority)
    }

    pub fn spawn_local<F, R>(self, future: F) -> MainThreadSpawnedTask<R>
    where
        F: Future<Output = R> + 'static,
        R: 'static,
    {
        admitted_local_task(self.binding, self.permit, future, self.high_priority)
    }

    /// Transfer this exact admission to a callback that constructs a local
    /// future on the main thread.
    ///
    /// `async_task::spawn_local` binds its runnable to the thread that creates
    /// it.  A background admission coordinator must therefore not call
    /// [`Self::spawn_local`] directly, even though the runnable will later be
    /// queued to the main thread.  This method first schedules a small `Send`
    /// bootstrap under the reserved admission.  The bootstrap executes on the
    /// main thread and hands the same non-cloneable reservation to `factory`,
    /// which may then safely call [`Self::spawn_local`].  No second scheduler
    /// slot is acquired during the handoff.
    pub fn handoff_to_main_thread_local<F>(self, factory: F) -> MainThreadSpawnedTask<()>
    where
        F: FnOnce(MainThreadSpawnReservation) + Send + 'static,
    {
        let admission = self.permit.receipt();
        let binding = Arc::clone(&self.binding);
        let wake_binding = Arc::clone(&binding);
        let high_priority = self.high_priority;
        let registration = SpawnedTaskRegistration {
            binding: Arc::clone(&binding),
            ticket: admission.task_ticket,
        };
        let (runnable, task) = async_task::spawn(
            async move {
                // The local task reuses this admission ticket. End bootstrap
                // tracking before the factory registers that successor.
                drop(registration);
                factory(self);
            },
            move |runnable| {
                let _receipt = wake_binding.schedule(runnable, admission, high_priority);
            },
        );
        let _ = binding.register_spawned_task(admission.task_ticket, runnable.waker());
        let initial_enqueue = binding.schedule(runnable, admission, high_priority);
        MainThreadSpawnedTask {
            task,
            admission,
            initial_enqueue,
        }
    }
}

impl<R> MainThreadSpawnedTask<R> {
    #[must_use]
    pub fn admission_receipt(&self) -> MainThreadAdmissionReceipt {
        self.admission
    }

    #[must_use]
    pub fn initial_enqueue_receipt(&self) -> MainThreadEnqueueReceipt {
        self.initial_enqueue
    }

    pub fn into_task(self) -> Task<R> {
        self.task
    }

    pub fn detach(self) {
        self.task.detach();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum MainThreadAdmissionError {
    #[error("estimated task size must be nonzero")]
    ZeroEstimatedBytes,
    #[error("scheduler generation is retired")]
    RetiredGeneration,
    #[error("scheduler task ticket authority is exhausted")]
    TicketExhausted,
    #[error(
        "scheduler task capacity exhausted: active={active}, capacity={capacity}, class={service_class:?}"
    )]
    TaskCapacityExhausted {
        active: usize,
        capacity: usize,
        service_class: MainThreadServiceClass,
    },
    #[error(
        "scheduler estimated-byte capacity exhausted: active={active}, requested={requested}, capacity={capacity}, class={service_class:?}"
    )]
    EstimatedByteCapacityExhausted {
        active: usize,
        requested: usize,
        capacity: usize,
        service_class: MainThreadServiceClass,
    },
}

#[derive(Debug)]
struct MainThreadAdmissionState {
    active_tasks: usize,
    active_estimated_bytes: usize,
    active_general_tasks: usize,
    active_general_estimated_bytes: usize,
    next_ticket: Option<NonZeroU64>,
    retired: bool,
}

#[derive(Debug)]
struct MainThreadAdmissionInner {
    queue_id: NonZeroU64,
    scheduler_generation: NonZeroU64,
    limits: MainThreadAdmissionLimits,
    state: Mutex<MainThreadAdmissionState>,
}

/// Queue-independent task-lifetime capacity authority.
///
/// A permit is acquired before an async task is allocated and held by the
/// future until it completes or is cancelled. Since `async-task` has at most
/// one runnable per task, a queue sized to the same admitted-task capacity can
/// always accept a wake for an already admitted task. Queue implementations
/// must not perform a second fallible slot admission for such wakes.
#[derive(Debug, Clone)]
pub struct MainThreadAdmissionController {
    inner: Arc<MainThreadAdmissionInner>,
}

impl MainThreadAdmissionController {
    #[must_use]
    pub fn new(
        queue_id: NonZeroU64,
        scheduler_generation: NonZeroU64,
        limits: MainThreadAdmissionLimits,
    ) -> Self {
        Self {
            inner: Arc::new(MainThreadAdmissionInner {
                queue_id,
                scheduler_generation,
                limits,
                state: Mutex::new(MainThreadAdmissionState {
                    active_tasks: 0,
                    active_estimated_bytes: 0,
                    active_general_tasks: 0,
                    active_general_estimated_bytes: 0,
                    next_ticket: NonZeroU64::new(1),
                    retired: false,
                }),
            }),
        }
    }

    #[must_use]
    pub fn identity(&self) -> MainThreadSchedulerIdentity {
        MainThreadSchedulerIdentity {
            queue_id: self.inner.queue_id,
            scheduler_generation: self.inner.scheduler_generation,
        }
    }

    pub fn try_admit(
        &self,
        service_class: MainThreadServiceClass,
        estimated_bytes: usize,
    ) -> std::result::Result<MainThreadTaskPermit, MainThreadAdmissionError> {
        let mut state = lock_or_recover(&self.inner.state);
        self.try_admit_locked(&mut state, service_class, estimated_bytes)
    }

    fn try_admit_locked(
        &self,
        state: &mut MainThreadAdmissionState,
        service_class: MainThreadServiceClass,
        estimated_bytes: usize,
    ) -> std::result::Result<MainThreadTaskPermit, MainThreadAdmissionError> {
        let Some(estimated_bytes) = NonZeroUsize::new(estimated_bytes) else {
            return Err(MainThreadAdmissionError::ZeroEstimatedBytes);
        };
        if state.retired {
            return Err(MainThreadAdmissionError::RetiredGeneration);
        }
        let Some(task_ticket) = state.next_ticket else {
            return Err(MainThreadAdmissionError::TicketExhausted);
        };

        let critical = service_class.is_correctness_critical();
        let task_capacity = if critical {
            self.inner.limits.task_capacity()
        } else {
            self.inner
                .limits
                .task_capacity()
                .saturating_sub(self.inner.limits.reserved_critical_tasks())
        };
        let active_tasks = if critical {
            state.active_tasks
        } else {
            state.active_general_tasks
        };
        let estimated_byte_capacity = if critical {
            self.inner.limits.estimated_byte_capacity()
        } else {
            self.inner
                .limits
                .estimated_byte_capacity()
                .saturating_sub(self.inner.limits.reserved_critical_estimated_bytes())
        };
        let active_estimated_bytes = if critical {
            state.active_estimated_bytes
        } else {
            state.active_general_estimated_bytes
        };
        // A request that can never fit must not become retryable merely
        // because another task currently occupies the task-count budget.
        if estimated_bytes.get() > estimated_byte_capacity {
            return Err(MainThreadAdmissionError::EstimatedByteCapacityExhausted {
                active: active_estimated_bytes,
                requested: estimated_bytes.get(),
                capacity: estimated_byte_capacity,
                service_class,
            });
        }
        if active_tasks >= task_capacity {
            return Err(MainThreadAdmissionError::TaskCapacityExhausted {
                active: active_tasks,
                capacity: task_capacity,
                service_class,
            });
        }
        let Some(prospective_estimated_bytes) =
            active_estimated_bytes.checked_add(estimated_bytes.get())
        else {
            return Err(MainThreadAdmissionError::EstimatedByteCapacityExhausted {
                active: active_estimated_bytes,
                requested: estimated_bytes.get(),
                capacity: estimated_byte_capacity,
                service_class,
            });
        };
        if prospective_estimated_bytes > estimated_byte_capacity {
            return Err(MainThreadAdmissionError::EstimatedByteCapacityExhausted {
                active: active_estimated_bytes,
                requested: estimated_bytes.get(),
                capacity: estimated_byte_capacity,
                service_class,
            });
        }

        let Some(total_tasks) = state.active_tasks.checked_add(1) else {
            return Err(MainThreadAdmissionError::TaskCapacityExhausted {
                active: state.active_tasks,
                capacity: self.inner.limits.task_capacity(),
                service_class,
            });
        };
        let Some(total_estimated_bytes) = state
            .active_estimated_bytes
            .checked_add(estimated_bytes.get())
        else {
            return Err(MainThreadAdmissionError::EstimatedByteCapacityExhausted {
                active: state.active_estimated_bytes,
                requested: estimated_bytes.get(),
                capacity: self.inner.limits.estimated_byte_capacity(),
                service_class,
            });
        };
        if total_tasks > self.inner.limits.task_capacity() {
            return Err(MainThreadAdmissionError::TaskCapacityExhausted {
                active: state.active_tasks,
                capacity: self.inner.limits.task_capacity(),
                service_class,
            });
        }
        if total_estimated_bytes > self.inner.limits.estimated_byte_capacity() {
            return Err(MainThreadAdmissionError::EstimatedByteCapacityExhausted {
                active: state.active_estimated_bytes,
                requested: estimated_bytes.get(),
                capacity: self.inner.limits.estimated_byte_capacity(),
                service_class,
            });
        }

        state.active_tasks = total_tasks;
        state.active_estimated_bytes = total_estimated_bytes;
        if !critical {
            state.active_general_tasks = state
                .active_general_tasks
                .checked_add(1)
                .expect("general task count was bounded by total task capacity");
            state.active_general_estimated_bytes = prospective_estimated_bytes;
        }
        state.next_ticket = task_ticket.get().checked_add(1).and_then(NonZeroU64::new);

        let receipt = MainThreadAdmissionReceipt {
            queue_id: self.inner.queue_id,
            scheduler_generation: self.inner.scheduler_generation,
            task_ticket,
            service_class,
            estimated_bytes,
            admitted_at: Instant::now(),
            snapshot_after_admission: self.snapshot_locked(state),
        };
        Ok(MainThreadTaskPermit {
            inner: MainThreadTaskPermitInner {
                controller: Arc::clone(&self.inner),
                service_class,
                estimated_bytes,
                receipt,
            },
        })
    }

    /// Classify initial admission without collapsing overload, retirement,
    /// invalid input, and identity exhaustion into one opaque error.
    ///
    /// Coalescing remains a queue-level decision because only the queue can
    /// prove that an exact-generation pending item was superseded.
    pub fn admit(
        &self,
        service_class: MainThreadServiceClass,
        estimated_bytes: usize,
    ) -> MainThreadAdmissionOutcome {
        let mut state = lock_or_recover(&self.inner.state);
        match self.try_admit_locked(&mut state, service_class, estimated_bytes) {
            Ok(permit) => MainThreadAdmissionOutcome::Admitted(permit),
            Err(error) => {
                let rejection = MainThreadAdmissionRejection {
                    queue_id: self.inner.queue_id,
                    scheduler_generation: self.inner.scheduler_generation,
                    service_class,
                    requested_estimated_bytes: estimated_bytes,
                    rejected_at: Instant::now(),
                    snapshot: self.snapshot_locked(&state),
                };
                match error {
                    MainThreadAdmissionError::ZeroEstimatedBytes => {
                        MainThreadAdmissionOutcome::InvalidSize(rejection)
                    }
                    MainThreadAdmissionError::RetiredGeneration => {
                        MainThreadAdmissionOutcome::RetiredGeneration(rejection)
                    }
                    MainThreadAdmissionError::TicketExhausted => {
                        MainThreadAdmissionOutcome::AuthorityExhausted(rejection)
                    }
                    MainThreadAdmissionError::EstimatedByteCapacityExhausted {
                        requested,
                        capacity,
                        ..
                    } if requested > capacity => MainThreadAdmissionOutcome::InvalidSize(rejection),
                    MainThreadAdmissionError::TaskCapacityExhausted { capacity: 0, .. } => {
                        MainThreadAdmissionOutcome::InvalidSize(rejection)
                    }
                    MainThreadAdmissionError::TaskCapacityExhausted { .. }
                    | MainThreadAdmissionError::EstimatedByteCapacityExhausted { .. } => {
                        MainThreadAdmissionOutcome::RetryableFull(rejection)
                    }
                }
            }
        }
    }

    pub fn retire(&self) {
        lock_or_recover(&self.inner.state).retired = true;
    }

    #[must_use]
    pub fn snapshot(&self) -> MainThreadAdmissionSnapshot {
        let state = lock_or_recover(&self.inner.state);
        self.snapshot_locked(&state)
    }

    fn snapshot_locked(&self, state: &MainThreadAdmissionState) -> MainThreadAdmissionSnapshot {
        MainThreadAdmissionSnapshot {
            active_tasks: state.active_tasks,
            active_estimated_bytes: state.active_estimated_bytes,
            active_general_tasks: state.active_general_tasks,
            active_general_estimated_bytes: state.active_general_estimated_bytes,
            task_capacity: self.inner.limits.task_capacity(),
            estimated_byte_capacity: self.inner.limits.estimated_byte_capacity(),
            retired: state.retired,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SpawnRegistryState {
    Running,
    Draining,
    Closed,
}

struct SpawnRegistry {
    state: SpawnRegistryState,
    tasks: HashMap<NonZeroU64, std::task::Waker>,
}

/// One exact scheduler generation and its infallible admitted-runnable lanes.
///
/// Tasks capture an `Arc` to this value before task allocation. Replacing the
/// process-current binding retires only new admission on the old controller;
/// already-admitted tasks retain the exact callbacks required to finish or
/// cancel on their original owner queue.
pub struct MainThreadSchedulerBinding {
    admission: MainThreadAdmissionController,
    high_priority: SharedMainThreadBoundScheduleFunc,
    low_priority: SharedMainThreadBoundScheduleFunc,
    retired: AtomicBool,
    registry: Mutex<SpawnRegistry>,
}

impl std::fmt::Debug for MainThreadSchedulerBinding {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("MainThreadSchedulerBinding")
            .field("identity", &self.admission.identity())
            .field("admission", &self.admission.snapshot())
            .finish_non_exhaustive()
    }
}

impl MainThreadSchedulerBinding {
    #[must_use]
    pub fn new(
        identity: MainThreadSchedulerIdentity,
        limits: MainThreadAdmissionLimits,
        high_priority: MainThreadBoundScheduleFunc,
        low_priority: MainThreadBoundScheduleFunc,
    ) -> Self {
        Self {
            admission: MainThreadAdmissionController::new(
                identity.queue_id,
                identity.scheduler_generation,
                limits,
            ),
            high_priority: Arc::from(high_priority),
            low_priority: Arc::from(low_priority),
            retired: AtomicBool::new(false),
            registry: Mutex::new(SpawnRegistry {
                state: SpawnRegistryState::Running,
                tasks: HashMap::with_capacity(limits.task_capacity()),
            }),
        }
    }

    #[must_use]
    pub fn identity(&self) -> MainThreadSchedulerIdentity {
        self.admission.identity()
    }

    #[must_use]
    pub fn admission_snapshot(&self) -> MainThreadAdmissionSnapshot {
        self.admission.snapshot()
    }

    fn register_spawned_task(
        &self,
        task_ticket: NonZeroU64,
        waker: std::task::Waker,
    ) -> Result<(), ()> {
        let mut registry = lock_or_recover(&self.registry);
        match registry.state {
            SpawnRegistryState::Closed => Err(()),
            SpawnRegistryState::Running | SpawnRegistryState::Draining => {
                registry.tasks.insert(task_ticket, waker);
                Ok(())
            }
        }
    }

    fn unregister_spawned_task(&self, task_ticket: NonZeroU64) {
        let mut registry = lock_or_recover(&self.registry);
        registry.tasks.remove(&task_ticket);
    }

    fn start_draining(&self) -> Vec<std::task::Waker> {
        let mut registry = lock_or_recover(&self.registry);
        registry.state = SpawnRegistryState::Draining;
        registry.tasks.values().cloned().collect()
    }

    fn try_close_and_drain(&self, queue: &SimpleExecutorQueue) -> Option<Vec<SpawnFunc>> {
        let mut registry = lock_or_recover(&self.registry);
        if !registry.tasks.is_empty() {
            return None;
        }
        // Retire the queue before exposing Closed to late reservations. Queue
        // callbacks are returned for disposal after both locks are released.
        let remaining = queue.retire_and_drain();
        registry.state = SpawnRegistryState::Closed;
        Some(remaining)
    }

    pub fn retire(&self) {
        self.retired.store(true, Ordering::Release);
        self.admission.retire();
    }

    #[must_use]
    pub fn is_retired(&self) -> bool {
        self.retired.load(Ordering::Acquire)
    }

    fn schedule(
        &self,
        runnable: Runnable,
        admission: MainThreadAdmissionReceipt,
        high_priority: bool,
    ) -> MainThreadEnqueueReceipt {
        let mut enqueue = if high_priority {
            (self.high_priority)(runnable, admission)
        } else {
            (self.low_priority)(runnable, admission)
        };
        enqueue.snapshot_after_enqueue.retired = self.is_retired();
        assert_eq!(
            (
                enqueue.queue_id,
                enqueue.scheduler_generation,
                enqueue.task_ticket
            ),
            (
                admission.queue_id,
                admission.scheduler_generation,
                admission.task_ticket,
            ),
            "bound scheduler returned enqueue authority for a different admitted task"
        );
        enqueue
    }

    fn try_admit(
        &self,
        service_class: MainThreadServiceClass,
        estimated_bytes: usize,
    ) -> MainThreadAdmissionOutcome {
        self.admission.admit(service_class, estimated_bytes)
    }
}

static MAIN_THREAD_ADMISSION_ACCOUNTING_ERRORS: AtomicU64 = AtomicU64::new(0);

#[must_use]
pub fn main_thread_admission_accounting_errors() -> u64 {
    MAIN_THREAD_ADMISSION_ACCOUNTING_ERRORS.load(Ordering::Relaxed)
}

#[derive(Debug)]
struct MainThreadTaskPermitInner {
    controller: Arc<MainThreadAdmissionInner>,
    service_class: MainThreadServiceClass,
    estimated_bytes: NonZeroUsize,
    receipt: MainThreadAdmissionReceipt,
}

impl Drop for MainThreadTaskPermitInner {
    fn drop(&mut self) {
        let mut state = lock_or_recover(&self.controller.state);
        let Some(active_tasks) = state.active_tasks.checked_sub(1) else {
            state.retired = true;
            MAIN_THREAD_ADMISSION_ACCOUNTING_ERRORS.fetch_add(1, Ordering::Relaxed);
            return;
        };
        let Some(active_estimated_bytes) = state
            .active_estimated_bytes
            .checked_sub(self.estimated_bytes.get())
        else {
            state.retired = true;
            MAIN_THREAD_ADMISSION_ACCOUNTING_ERRORS.fetch_add(1, Ordering::Relaxed);
            return;
        };
        let general_after_release = if self.service_class.is_correctness_critical() {
            None
        } else {
            let Some(active_general_tasks) = state.active_general_tasks.checked_sub(1) else {
                state.retired = true;
                MAIN_THREAD_ADMISSION_ACCOUNTING_ERRORS.fetch_add(1, Ordering::Relaxed);
                return;
            };
            let Some(active_general_estimated_bytes) = state
                .active_general_estimated_bytes
                .checked_sub(self.estimated_bytes.get())
            else {
                state.retired = true;
                MAIN_THREAD_ADMISSION_ACCOUNTING_ERRORS.fetch_add(1, Ordering::Relaxed);
                return;
            };
            Some((active_general_tasks, active_general_estimated_bytes))
        };

        state.active_tasks = active_tasks;
        state.active_estimated_bytes = active_estimated_bytes;
        if let Some((active_general_tasks, active_general_estimated_bytes)) = general_after_release
        {
            state.active_general_tasks = active_general_tasks;
            state.active_general_estimated_bytes = active_general_estimated_bytes;
        }
    }
}

/// Unique task-lifetime capacity permit. This value is intentionally not
/// cloneable: exactly one future owns release authority.
#[derive(Debug)]
#[must_use = "dropping the permit releases its reserved scheduler capacity"]
pub struct MainThreadTaskPermit {
    inner: MainThreadTaskPermitInner,
}

impl MainThreadTaskPermit {
    #[must_use]
    pub fn receipt(&self) -> MainThreadAdmissionReceipt {
        self.inner.receipt
    }

    #[must_use = "the admitted future must be polled or scheduled"]
    pub fn bind<F: Future>(self, future: F) -> MainThreadAdmittedFuture<F> {
        MainThreadAdmittedFuture {
            future: Box::pin(future),
            permit: Some(self),
        }
    }
}

/// Future wrapper that releases task-lifetime scheduler capacity at the exact
/// completion or cancellation boundary.
#[must_use = "futures do nothing unless polled or scheduled"]
pub struct MainThreadAdmittedFuture<F> {
    future: Pin<Box<F>>,
    permit: Option<MainThreadTaskPermit>,
}

impl<F: Future> Future for MainThreadAdmittedFuture<F> {
    type Output = F::Output;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        match this.future.as_mut().poll(cx) {
            Poll::Ready(output) => {
                drop(this.permit.take());
                Poll::Ready(output)
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

#[cfg(any(test, feature = "test-support"))]
fn no_scheduler_configured(_: Runnable) {
    panic!("no scheduler has been configured");
}

#[cfg(any(test, feature = "test-support"))]
lazy_static::lazy_static! {
    static ref ON_MAIN_THREAD: Mutex<SharedScheduleFunc> =
        Mutex::new(Arc::new(no_scheduler_configured));
    static ref ON_MAIN_THREAD_LOW_PRI: Mutex<SharedScheduleFunc> =
        Mutex::new(Arc::new(no_scheduler_configured));
}

lazy_static::lazy_static! {
    static ref BOUND_MAIN_THREAD_SCHEDULER: Mutex<Option<Arc<MainThreadSchedulerBinding>>> =
        Mutex::new(None);
    static ref SCOPED_EXECUTOR: Mutex<ScopedExecutorRegistry> =
        Mutex::new(ScopedExecutorRegistry::default());
    static ref SCOPED_EXECUTOR_AVAILABLE: Condvar = Condvar::new();
}

static SCHEDULER_CONFIGURED: AtomicBool = AtomicBool::new(false);

const BACKGROUND_TASK_CAPACITY: usize = 4_096;
const BACKGROUND_ESTIMATED_BYTE_CAPACITY: usize = 64 * 1024 * 1024;

#[derive(Debug, Default)]
struct BackgroundAdmissionState {
    active_tasks: usize,
    active_estimated_bytes: usize,
}

#[derive(Debug, Error)]
pub enum BackgroundSpawnError {
    #[error("background task estimated size must be nonzero")]
    ZeroEstimatedBytes,
    #[error("background task capacity exhausted: active={active}, capacity={capacity}")]
    TaskCapacityExhausted { active: usize, capacity: usize },
    #[error(
        "background estimated-byte capacity exhausted: active={active}, requested={requested}, capacity={capacity}"
    )]
    EstimatedByteCapacityExhausted {
        active: usize,
        requested: usize,
        capacity: usize,
    },
    #[error("background executor worker could not start: {0}")]
    WorkerUnavailable(String),
    #[error("background I/O runtime rejected the task: {0}")]
    IoTaskRejected(String),
}

#[derive(Debug)]
struct BackgroundTaskPermit {
    estimated_bytes: usize,
}

impl Drop for BackgroundTaskPermit {
    fn drop(&mut self) {
        let mut state = lock_or_recover(&BACKGROUND_ADMISSION);
        state.active_tasks = state.active_tasks.saturating_sub(1);
        state.active_estimated_bytes = state
            .active_estimated_bytes
            .saturating_sub(self.estimated_bytes);
    }
}

/// Capacity reserved for one Send-capable background I/O future.
///
/// The future is constructed only after this reservation succeeds. Spawning is
/// infallible because one executor worker and the exact task/byte capacity are
/// already owned by the reservation.
#[derive(Debug)]
#[must_use = "a background reservation must be spawned or dropped"]
pub struct BackgroundSpawnReservation {
    executor: Arc<Executor<'static>>,
    permit: BackgroundTaskPermit,
}

impl BackgroundSpawnReservation {
    pub fn spawn<F>(self, future: F)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let Self { executor, permit } = self;
        executor
            .spawn(async move {
                let _permit = permit;
                future.await;
            })
            .detach();
    }

    /// Poll reactor-backed I/O as an owned runtime task, retaining admission
    /// until that task settles. Polling socket futures directly on the outer
    /// async executor cannot drive delayed asupersync readiness (the same
    /// distinction documented by `block_on_io`), and blocking that executor
    /// would stall every other background owner.
    pub fn spawn_io<F>(self, future: F) -> std::result::Result<(), BackgroundSpawnError>
    where
        F: Future<Output = ()> + Send + 'static,
    {
        #[cfg(feature = "async-asupersync")]
        {
            let Self { executor, permit } = self;
            let task = ASUPERSYNC_RUNTIME
                .handle()
                .try_spawn_checked(future)
                .map_err(|error| BackgroundSpawnError::IoTaskRejected(error.to_string()))?;
            executor
                .spawn(async move {
                    let _permit = permit;
                    let _settlement = task.await;
                })
                .detach();
        }
        #[cfg(not(feature = "async-asupersync"))]
        self.spawn(future);
        Ok(())
    }
}

lazy_static::lazy_static! {
    static ref BACKGROUND_ADMISSION: Mutex<BackgroundAdmissionState> =
        Mutex::new(BackgroundAdmissionState::default());
    static ref BACKGROUND_EXECUTOR: std::result::Result<Arc<Executor<'static>>, String> =
        start_background_executor();
}

/// The QoS class of every thread that runs promise's async work: the
/// background executor's thread (the GUI's pane-output and render-wake
/// workers run there) and both runtimes' workers (socket and timer
/// readiness for main-thread futures, `block_on` bridges). The user waits on
/// all of it, so none of it may queue behind the host's default-class load
/// (ft-yccm0.6).
const ASYNC_THREAD_QOS: procinfo::ThreadQos = procinfo::ThreadQos::UserInitiated;

/// A current-thread runtime whose threads (its worker and any blocking-pool
/// threads) are named `prefix-N` and start at [`ASYNC_THREAD_QOS`].
#[cfg(feature = "async-asupersync")]
fn promise_runtime_builder(prefix: &str) -> asupersync::runtime::RuntimeBuilder {
    asupersync::runtime::RuntimeBuilder::current_thread()
        .thread_name_prefix(prefix)
        .on_thread_start(|| procinfo::start_thread_at(ASYNC_THREAD_QOS))
}

fn start_background_executor() -> std::result::Result<Arc<Executor<'static>>, String> {
    let executor = Arc::new(Executor::new());
    let worker_executor = Arc::clone(&executor);
    #[cfg(feature = "async-asupersync")]
    let worker = {
        // This worker owns a dedicated reactor. Reusing ASUPERSYNC_RUNTIME here
        // would hold its current-thread `block_on` forever and starve unrelated
        // synchronous I/O bridges.
        let runtime = promise_runtime_builder("promise-background")
            .build()
            .map_err(|err| err.to_string())?;
        std::thread::Builder::new()
            .name("promise-background-io".to_string())
            .spawn(move || {
                procinfo::start_thread_at(ASYNC_THREAD_QOS);
                runtime.block_on(worker_executor.run(std::future::pending::<()>()))
            })
    };
    #[cfg(not(feature = "async-asupersync"))]
    let worker = std::thread::Builder::new()
        .name("promise-background-io".to_string())
        .spawn(move || {
            procinfo::start_thread_at(ASYNC_THREAD_QOS);
            async_io::block_on(worker_executor.run(std::future::pending::<()>()))
        });

    worker
        .map(|_worker| executor)
        .map_err(|err| err.to_string())
}

/// Reserve bounded background I/O capacity before constructing a future.
pub fn try_reserve_background_task(
    estimated_bytes: usize,
) -> std::result::Result<BackgroundSpawnReservation, BackgroundSpawnError> {
    if estimated_bytes == 0 {
        return Err(BackgroundSpawnError::ZeroEstimatedBytes);
    }
    let executor = match &*BACKGROUND_EXECUTOR {
        Ok(executor) => Arc::clone(executor),
        Err(err) => return Err(BackgroundSpawnError::WorkerUnavailable(err.clone())),
    };
    let mut state = lock_or_recover(&BACKGROUND_ADMISSION);
    if state.active_tasks >= BACKGROUND_TASK_CAPACITY {
        return Err(BackgroundSpawnError::TaskCapacityExhausted {
            active: state.active_tasks,
            capacity: BACKGROUND_TASK_CAPACITY,
        });
    }
    let Some(next_estimated_bytes) = state.active_estimated_bytes.checked_add(estimated_bytes)
    else {
        return Err(BackgroundSpawnError::EstimatedByteCapacityExhausted {
            active: state.active_estimated_bytes,
            requested: estimated_bytes,
            capacity: BACKGROUND_ESTIMATED_BYTE_CAPACITY,
        });
    };
    if next_estimated_bytes > BACKGROUND_ESTIMATED_BYTE_CAPACITY {
        return Err(BackgroundSpawnError::EstimatedByteCapacityExhausted {
            active: state.active_estimated_bytes,
            requested: estimated_bytes,
            capacity: BACKGROUND_ESTIMATED_BYTE_CAPACITY,
        });
    }
    state.active_tasks += 1;
    state.active_estimated_bytes = next_estimated_bytes;
    drop(state);
    Ok(BackgroundSpawnReservation {
        executor,
        permit: BackgroundTaskPermit { estimated_bytes },
    })
}

#[cfg(feature = "async-asupersync")]
static ASUPERSYNC_RUNTIME: std::sync::LazyLock<asupersync::runtime::Runtime> =
    std::sync::LazyLock::new(|| {
        promise_runtime_builder("promise-block-on")
            .build()
            .expect("failed to build asupersync runtime")
    });

fn lock_or_recover<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => {
            mutex.clear_poison();
            poisoned.into_inner()
        }
    }
}

// === Main-thread dispatch detection ===
//
// SpawnQueue dispatchers wrap each popped main-thread task in
// `enter_main_thread_dispatch_scope`. `block_on` queries the flag and
// refuses to run when doing so would self-deadlock the main thread
// (the run loop cannot pump while the dispatcher is blocked here).
thread_local! {
    static IN_MAIN_THREAD_DISPATCH: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
    #[cfg(feature = "async-asupersync")]
    static IN_BLOCK_ON_IO_TASK_POLL: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
}

#[cfg(feature = "async-asupersync")]
struct BlockOnIoTaskPollScope {
    previous: bool,
    _not_send: std::marker::PhantomData<*const ()>,
}

#[cfg(feature = "async-asupersync")]
impl Drop for BlockOnIoTaskPollScope {
    fn drop(&mut self) {
        IN_BLOCK_ON_IO_TASK_POLL.with(|flag| flag.set(self.previous));
    }
}

#[cfg(feature = "async-asupersync")]
fn enter_block_on_io_task_poll_scope() -> BlockOnIoTaskPollScope {
    let previous = IN_BLOCK_ON_IO_TASK_POLL.with(|flag| flag.replace(true));
    BlockOnIoTaskPollScope {
        previous,
        _not_send: std::marker::PhantomData,
    }
}

#[cfg(feature = "async-asupersync")]
fn is_in_block_on_io_task_poll() -> bool {
    IN_BLOCK_ON_IO_TASK_POLL.with(std::cell::Cell::get)
}

/// RAII guard returned by [`enter_main_thread_dispatch_scope`]. While
/// held, [`is_in_main_thread_dispatch`] returns `true` on this thread.
///
/// The guard remembers the flag's previous value and restores it on
/// drop, so nested scopes compose correctly: dropping the inner scope
/// does not exit the outer scope's invariant. `!Send` so the guard
/// cannot escape the thread whose flag it owns.
#[must_use = "the dispatch scope ends when this guard is dropped"]
pub struct MainThreadDispatchScope {
    prev: bool,
    _not_send: std::marker::PhantomData<*const ()>,
}

impl Drop for MainThreadDispatchScope {
    fn drop(&mut self) {
        IN_MAIN_THREAD_DISPATCH.with(|f| f.set(self.prev));
    }
}

/// Mark this thread as actively running a task popped from the
/// main-thread spawn queue. Returns a guard whose drop restores the
/// previous flag value (so nested scopes are safe even though, in
/// current practice, dispatchers don't nest — re-entry of the CFRunLoop
/// observer is filtered separately in `frankenterm/window/src/spawn.rs`).
pub fn enter_main_thread_dispatch_scope() -> MainThreadDispatchScope {
    let prev = IN_MAIN_THREAD_DISPATCH.with(|f| f.replace(true));
    MainThreadDispatchScope {
        prev,
        _not_send: std::marker::PhantomData,
    }
}

/// True iff this thread is currently inside a task popped from the
/// main-thread spawn queue.
pub fn is_in_main_thread_dispatch() -> bool {
    IN_MAIN_THREAD_DISPATCH.with(|f| f.get())
}

/// Assert that we are NOT inside a main-thread dispatch. Used by
/// `block_on` to refuse self-deadlock.
#[inline]
fn assert_not_in_main_thread_dispatch() {
    if is_in_main_thread_dispatch() {
        block_on_main_thread_panic();
    }
}

#[cold]
#[inline(never)]
fn block_on_main_thread_panic() -> ! {
    panic!(
        "promise::spawn::block_on called while running a task on the \
         main-thread spawn queue: this would deadlock the GUI (the main \
         thread cannot pump its event loop while blocked here). Use an \
         async `.await` path, or hand the blocking work off via \
         `spawn_into_new_thread`."
    );
}

#[cfg(test)]
fn schedule_runnable(runnable: Runnable, high_pri: bool) {
    capture_scheduler(high_pri)(runnable);
}

#[cfg(any(test, feature = "test-support"))]
fn capture_scheduler(high_pri: bool) -> SharedScheduleFunc {
    let guard = if high_pri {
        lock_or_recover(&ON_MAIN_THREAD)
    } else {
        lock_or_recover(&ON_MAIN_THREAD_LOW_PRI)
    };
    Arc::clone(&*guard)
}

pub fn is_scheduler_configured() -> bool {
    #[cfg(any(test, feature = "test-support"))]
    {
        if current_thread_scheduler_binding().is_some() {
            return true;
        }
    }
    SCHEDULER_CONFIGURED.load(Ordering::Relaxed)
        || lock_or_recover(&SCOPED_EXECUTOR).executor.is_some()
        || lock_or_recover(&BOUND_MAIN_THREAD_SCHEDULER).is_some()
}

/// Publish one exact admission-aware scheduler generation.
///
/// The previous generation is retired while the registry lock still excludes
/// new captures. A racing producer therefore either admits on the old
/// generation before retirement or observes the replacement; it cannot admit
/// new work on the old generation after the replacement linearizes.
pub fn set_bounded_main_thread_scheduler(binding: Arc<MainThreadSchedulerBinding>) {
    let mut current = lock_or_recover(&BOUND_MAIN_THREAD_SCHEDULER);
    if let Some(previous) = current.as_ref() {
        previous.retire();
    }
    *current = Some(binding);
    SCHEDULER_CONFIGURED.store(true, Ordering::Relaxed);
}

fn capture_bounded_main_thread_scheduler() -> Option<Arc<MainThreadSchedulerBinding>> {
    #[cfg(any(test, feature = "test-support"))]
    {
        if let Some(binding) = current_thread_scheduler_binding() {
            return Some(binding);
        }
    }
    let scoped = lock_or_recover(&SCOPED_EXECUTOR)
        .binding
        .as_ref()
        .map(Arc::clone);
    scoped.or_else(|| {
        lock_or_recover(&BOUND_MAIN_THREAD_SCHEDULER)
            .as_ref()
            .map(Arc::clone)
    })
}

#[cfg(any(test, feature = "test-support"))]
fn clear_bounded_main_thread_scheduler() {
    let previous = {
        let mut current = lock_or_recover(&BOUND_MAIN_THREAD_SCHEDULER);
        if let Some(previous) = current.as_ref() {
            previous.retire();
        }
        current.take()
    };
    drop(previous);
}

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    static CURRENT_THREAD_SCHEDULER: std::cell::RefCell<Option<Arc<MainThreadSchedulerBinding>>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(any(test, feature = "test-support"))]
fn current_thread_scheduler_binding() -> Option<Arc<MainThreadSchedulerBinding>> {
    CURRENT_THREAD_SCHEDULER
        .try_with(|slot| slot.borrow().as_ref().map(Arc::clone))
        .ok()
        .flatten()
}

/// Route main-thread reservations made on the calling thread, and only
/// those, to `binding` until the returned guard drops.
///
/// [`set_bounded_main_thread_scheduler`] is process-wide. A test that
/// installs a capturing, rejecting or panicking scheduler there also
/// captures, rejects or panics the main-thread work of every test running
/// beside it, and its own capture receives theirs. A thread binding takes
/// precedence over the scoped and global schedulers, but only for
/// reservations made on this thread. Work it admitted keeps the binding when
/// woken from another thread.
#[cfg(any(test, feature = "test-support"))]
pub fn bind_main_thread_scheduler_on_current_thread(
    binding: Arc<MainThreadSchedulerBinding>,
) -> CurrentThreadSchedulerBinding {
    let previous = CURRENT_THREAD_SCHEDULER.with(|slot| slot.replace(Some(Arc::clone(&binding))));
    CurrentThreadSchedulerBinding {
        binding,
        previous,
        _owner_affinity: std::marker::PhantomData,
    }
}

/// Retires its binding and restores the thread's previous one when dropped.
#[cfg(any(test, feature = "test-support"))]
#[must_use = "the thread binding ends when this guard drops"]
pub struct CurrentThreadSchedulerBinding {
    binding: Arc<MainThreadSchedulerBinding>,
    previous: Option<Arc<MainThreadSchedulerBinding>>,
    // The slot belongs to one thread. Dropping the guard on another would
    // restore this thread's previous binding over that thread's own.
    _owner_affinity: std::marker::PhantomData<std::rc::Rc<()>>,
}

#[cfg(any(test, feature = "test-support"))]
impl Drop for CurrentThreadSchedulerBinding {
    fn drop(&mut self) {
        self.binding.retire();
        let previous = self.previous.take();
        let replaced = CURRENT_THREAD_SCHEDULER.try_with(|slot| slot.replace(previous));
        if !std::thread::panicking() {
            assert!(
                matches!(&replaced, Ok(Some(current)) if Arc::ptr_eq(current, &self.binding)),
                "thread scheduler bindings must be released innermost first"
            );
        }
    }
}

/// Install the retired unclassified scheduler harness for fault-injection
/// tests.
///
/// Shipping embeddings use [`set_bounded_main_thread_scheduler`]. This seam is
/// deliberately absent from default production builds so a new producer
/// cannot bypass service-class, byte-budget, and exact-generation admission.
#[cfg(any(test, feature = "test-support"))]
pub fn set_schedulers(main: ScheduleFunc, low_pri: ScheduleFunc) {
    clear_bounded_main_thread_scheduler();
    *lock_or_recover(&ON_MAIN_THREAD) = Arc::from(main);
    *lock_or_recover(&ON_MAIN_THREAD_LOW_PRI) = Arc::from(low_pri);
    SCHEDULER_CONFIGURED.store(true, Ordering::Relaxed);
}

fn rejected_spawn_outcome<R>(outcome: MainThreadAdmissionOutcome) -> MainThreadSpawnOutcome<R> {
    match outcome {
        MainThreadAdmissionOutcome::Admitted(_) => {
            unreachable!("admitted permit must be consumed before rejection mapping")
        }
        MainThreadAdmissionOutcome::Coalesced(receipt) => {
            MainThreadSpawnOutcome::Coalesced(receipt)
        }
        MainThreadAdmissionOutcome::RetryableFull(rejection) => {
            MainThreadSpawnOutcome::RetryableFull(rejection)
        }
        MainThreadAdmissionOutcome::RetiredGeneration(rejection) => {
            MainThreadSpawnOutcome::RetiredGeneration(rejection)
        }
        MainThreadAdmissionOutcome::InvalidSize(rejection) => {
            MainThreadSpawnOutcome::InvalidSize(rejection)
        }
        MainThreadAdmissionOutcome::AuthorityExhausted(rejection) => {
            MainThreadSpawnOutcome::AuthorityExhausted(rejection)
        }
    }
}

struct SpawnedTaskRegistration {
    binding: Arc<MainThreadSchedulerBinding>,
    ticket: NonZeroU64,
}

impl Drop for SpawnedTaskRegistration {
    fn drop(&mut self) {
        self.binding.unregister_spawned_task(self.ticket);
    }
}

struct AdmittedFutureWakerCleanup<F> {
    // Declaration order keeps the task registered until its payload is dropped.
    future: MainThreadAdmittedFuture<F>,
    _registration: SpawnedTaskRegistration,
}

impl<F: Future> Future for AdmittedFutureWakerCleanup<F> {
    type Output = F::Output;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        Pin::new(&mut self.future).poll(cx)
    }
}

fn admitted_send_task<F, R>(
    binding: Arc<MainThreadSchedulerBinding>,
    permit: MainThreadTaskPermit,
    future: F,
    high_priority: bool,
) -> MainThreadSpawnedTask<R>
where
    F: Future<Output = R> + Send + 'static,
    R: Send + 'static,
{
    let admission = permit.receipt();
    let wake_binding = Arc::clone(&binding);
    let cleanup_binding = Arc::clone(&binding);
    let task_ticket = admission.task_ticket;
    let bound_future = permit.bind(future);
    let wrapped = AdmittedFutureWakerCleanup {
        future: bound_future,
        _registration: SpawnedTaskRegistration {
            binding: cleanup_binding,
            ticket: task_ticket,
        },
    };
    let (runnable, task) = async_task::spawn(wrapped, move |runnable| {
        let _receipt = wake_binding.schedule(runnable, admission, high_priority);
    });
    // Closed implies the bound queue is already retired. Its callback cancels
    // this unpolled task on the creating thread and returns real queue state.
    let _ = binding.register_spawned_task(task_ticket, runnable.waker());
    let initial_enqueue = binding.schedule(runnable, admission, high_priority);
    MainThreadSpawnedTask {
        task,
        admission,
        initial_enqueue,
    }
}

fn admitted_local_task<F, R>(
    binding: Arc<MainThreadSchedulerBinding>,
    permit: MainThreadTaskPermit,
    future: F,
    high_priority: bool,
) -> MainThreadSpawnedTask<R>
where
    F: Future<Output = R> + 'static,
    R: 'static,
{
    let admission = permit.receipt();
    let wake_binding = Arc::clone(&binding);
    let cleanup_binding = Arc::clone(&binding);
    let task_ticket = admission.task_ticket;
    let bound_future = permit.bind(future);
    let wrapped = AdmittedFutureWakerCleanup {
        future: bound_future,
        _registration: SpawnedTaskRegistration {
            binding: cleanup_binding,
            ticket: task_ticket,
        },
    };
    let (runnable, task) = async_task::spawn_local(wrapped, move |runnable| {
        let _receipt = wake_binding.schedule(runnable, admission, high_priority);
    });
    let _ = binding.register_spawned_task(task_ticket, runnable.waker());
    let initial_enqueue = binding.schedule(runnable, admission, high_priority);
    MainThreadSpawnedTask {
        task,
        admission,
        initial_enqueue,
    }
}

fn rejected_reservation_outcome(
    outcome: MainThreadAdmissionOutcome,
) -> MainThreadReservationOutcome {
    match outcome {
        MainThreadAdmissionOutcome::Admitted(_) => {
            unreachable!("admitted permit must be consumed before rejection mapping")
        }
        MainThreadAdmissionOutcome::Coalesced(receipt) => {
            MainThreadReservationOutcome::Coalesced(receipt)
        }
        MainThreadAdmissionOutcome::RetryableFull(rejection) => {
            MainThreadReservationOutcome::RetryableFull(rejection)
        }
        MainThreadAdmissionOutcome::RetiredGeneration(rejection) => {
            MainThreadReservationOutcome::RetiredGeneration(rejection)
        }
        MainThreadAdmissionOutcome::InvalidSize(rejection) => {
            MainThreadReservationOutcome::InvalidSize(rejection)
        }
        MainThreadAdmissionOutcome::AuthorityExhausted(rejection) => {
            MainThreadReservationOutcome::AuthorityExhausted(rejection)
        }
    }
}

fn try_reserve_main_thread_impl(
    service_class: MainThreadServiceClass,
    estimated_bytes: usize,
    high_priority: bool,
) -> MainThreadReservationOutcome {
    let Some(binding) = capture_bounded_main_thread_scheduler() else {
        return MainThreadReservationOutcome::SchedulerUnavailable;
    };
    match binding.try_admit(service_class, estimated_bytes) {
        MainThreadAdmissionOutcome::Admitted(permit) => {
            MainThreadReservationOutcome::Reserved(MainThreadSpawnReservation {
                binding,
                permit,
                high_priority,
            })
        }
        rejected => rejected_reservation_outcome(rejected),
    }
}

/// Reserve capacity before constructing or moving producer-owned task state.
/// This lets rejection paths retain their response/rollback authority.
pub fn try_reserve_main_thread(
    service_class: MainThreadServiceClass,
    estimated_bytes: usize,
) -> MainThreadReservationOutcome {
    try_reserve_main_thread_impl(service_class, estimated_bytes, true)
}

/// Checks intrinsic fit, ignoring occupancy. This is not a reservation:
/// callers must still acquire each permit before mutation. Both Interactive
/// and Render consume the general partition; critical reserves are excluded.
pub fn main_thread_general_batch_fits(tasks: usize, bytes: usize) -> Option<bool> {
    let binding = capture_bounded_main_thread_scheduler()?;
    let limits = binding.admission.inner.limits;
    Some(
        tasks <= limits.task_capacity() - limits.reserved_critical_tasks()
            && bytes
                <= limits.estimated_byte_capacity() - limits.reserved_critical_estimated_bytes(),
    )
}

/// Low-priority variant of [`try_reserve_main_thread`].
pub fn try_reserve_main_thread_with_low_priority(
    service_class: MainThreadServiceClass,
    estimated_bytes: usize,
) -> MainThreadReservationOutcome {
    try_reserve_main_thread_impl(service_class, estimated_bytes, false)
}

/// Attempt to create a `Send` task on the exact current bounded main-thread
/// scheduler. No task is allocated for a rejected attempt.
pub fn try_spawn_into_main_thread_with_admission<F, R>(
    service_class: MainThreadServiceClass,
    estimated_bytes: usize,
    future: F,
) -> MainThreadSpawnOutcome<R>
where
    F: Future<Output = R> + Send + 'static,
    R: Send + 'static,
{
    let Some(binding) = capture_bounded_main_thread_scheduler() else {
        return MainThreadSpawnOutcome::SchedulerUnavailable;
    };
    match binding.try_admit(service_class, estimated_bytes) {
        MainThreadAdmissionOutcome::Admitted(permit) => {
            MainThreadSpawnOutcome::Spawned(admitted_send_task(binding, permit, future, true))
        }
        rejected => rejected_spawn_outcome(rejected),
    }
}

/// Low-priority variant of [`try_spawn_into_main_thread_with_admission`].
pub fn try_spawn_into_main_thread_with_low_priority_admission<F, R>(
    service_class: MainThreadServiceClass,
    estimated_bytes: usize,
    future: F,
) -> MainThreadSpawnOutcome<R>
where
    F: Future<Output = R> + Send + 'static,
    R: Send + 'static,
{
    let Some(binding) = capture_bounded_main_thread_scheduler() else {
        return MainThreadSpawnOutcome::SchedulerUnavailable;
    };
    match binding.try_admit(service_class, estimated_bytes) {
        MainThreadAdmissionOutcome::Admitted(permit) => {
            MainThreadSpawnOutcome::Spawned(admitted_send_task(binding, permit, future, false))
        }
        rejected => rejected_spawn_outcome(rejected),
    }
}

/// Attempt to create a thread-local task on the exact current bounded
/// main-thread scheduler. No task is allocated for a rejected attempt.
pub fn try_spawn_with_admission<F, R>(
    service_class: MainThreadServiceClass,
    estimated_bytes: usize,
    future: F,
) -> MainThreadSpawnOutcome<R>
where
    F: Future<Output = R> + 'static,
    R: 'static,
{
    let Some(binding) = capture_bounded_main_thread_scheduler() else {
        return MainThreadSpawnOutcome::SchedulerUnavailable;
    };
    match binding.try_admit(service_class, estimated_bytes) {
        MainThreadAdmissionOutcome::Admitted(permit) => {
            MainThreadSpawnOutcome::Spawned(admitted_local_task(binding, permit, future, true))
        }
        rejected => rejected_spawn_outcome(rejected),
    }
}

/// Low-priority variant of [`try_spawn_with_admission`].
pub fn try_spawn_with_low_priority_admission<F, R>(
    service_class: MainThreadServiceClass,
    estimated_bytes: usize,
    future: F,
) -> MainThreadSpawnOutcome<R>
where
    F: Future<Output = R> + 'static,
    R: 'static,
{
    let Some(binding) = capture_bounded_main_thread_scheduler() else {
        return MainThreadSpawnOutcome::SchedulerUnavailable;
    };
    match binding.try_admit(service_class, estimated_bytes) {
        MainThreadAdmissionOutcome::Admitted(permit) => {
            MainThreadSpawnOutcome::Spawned(admitted_local_task(binding, permit, future, false))
        }
        rejected => rejected_spawn_outcome(rejected),
    }
}

/// Spawn a new thread to execute the provided function.
/// Returns a future that can be awaited to yield the return value from the
/// thread. The future is driven by its caller's executor; completion does not
/// enqueue a second runnable on the main-thread scheduler.
/// Can be called from any thread.
pub fn spawn_into_new_thread<F, T>(f: F) -> impl Future<Output = Result<T>> + Send
where
    F: FnOnce() -> Result<T>,
    F: Send + 'static,
    T: Send + 'static,
{
    let (tx, rx) = bounded(1);

    let thread_tx = tx.clone();
    if let Err(err) = std::thread::Builder::new()
        .name("promise-worker".to_string())
        .spawn(move || {
            let res = f();
            let _ = thread_tx.send(res);
        })
    {
        let _ = tx.send(Err(anyhow!("failed to spawn promise worker thread: {err}")));
    }
    drop(tx);

    async move {
        match rx.into_recv_async().await {
            Ok(result) => result,
            Err(_) => Err(anyhow!("thread terminated without providing a result")),
        }
    }
}

#[cfg(any(test, feature = "test-support"))]
fn get_scoped() -> Option<Arc<Executor<'static>>> {
    lock_or_recover(&SCOPED_EXECUTOR)
        .executor
        .as_ref()
        .map(Arc::clone)
}

/// Spawn a future into the main thread; it will be polled in the
/// main thread.
/// This function can be called from any thread.
/// If you are on the main thread already, consider using
/// spawn() instead to lift the `Send` requirement.
#[cfg(any(test, feature = "test-support"))]
pub fn spawn_into_main_thread<F, R>(future: F) -> Task<R>
where
    F: Future<Output = R> + Send + 'static,
    R: Send + 'static,
{
    if let Some(executor) = get_scoped() {
        return executor.spawn(future);
    }
    let scheduler = capture_scheduler(true);
    let (runnable, task) = async_task::spawn(future, move |runnable| scheduler(runnable));
    runnable.schedule();
    task
}

/// Spawn a future into the main thread; it will be polled in
/// the main thread in the low priority queue--all other normal
/// priority items will be drained before considering low priority
/// spawns.
/// If you are on the main thread already, consider using `spawn_with_low_priority`
/// instead to lift the `Send` requirement.
#[cfg(any(test, feature = "test-support"))]
pub fn spawn_into_main_thread_with_low_priority<F, R>(future: F) -> Task<R>
where
    F: Future<Output = R> + Send + 'static,
    R: Send + 'static,
{
    if let Some(executor) = get_scoped() {
        return executor.spawn(future);
    }
    let scheduler = capture_scheduler(false);
    let (runnable, task) = async_task::spawn(future, move |runnable| scheduler(runnable));
    runnable.schedule();
    task
}

/// Spawn a future with normal priority.
#[cfg(any(test, feature = "test-support"))]
pub fn spawn<F, R>(future: F) -> Task<R>
where
    F: Future<Output = R> + 'static,
    R: 'static,
{
    let scheduler = capture_scheduler(true);
    let (runnable, task) = async_task::spawn_local(future, move |runnable| scheduler(runnable));
    runnable.schedule();
    task
}

/// Spawn a future with low priority; it will be polled only after
/// all other normal priority items are processed.
#[cfg(any(test, feature = "test-support"))]
pub fn spawn_with_low_priority<F, R>(future: F) -> Task<R>
where
    F: Future<Output = R> + 'static,
    R: 'static,
{
    let scheduler = capture_scheduler(false);
    let (runnable, task) = async_task::spawn_local(future, move |runnable| scheduler(runnable));
    runnable.schedule();
    task
}

/// Sleep for the specified duration.
///
/// This helper centralizes timer usage so call-sites can remain runtime-agnostic.
#[cfg(feature = "async-asupersync")]
pub async fn sleep(duration: std::time::Duration) {
    asupersync::time::sleep(asupersync::time::wall_now(), duration).await;
}

/// Sleep for the specified duration.
///
/// This helper centralizes timer usage so call-sites can remain runtime-agnostic.
#[cfg(not(feature = "async-asupersync"))]
pub async fn sleep(duration: std::time::Duration) {
    async_io::Timer::after(duration).await;
}

/// Block the current thread until the passed future completes.
///
/// Panics if called from a task running on the main-thread spawn queue
/// (see [`is_in_main_thread_dispatch`]): blocking the dispatcher
/// deadlocks the GUI because the run loop can't pump while we're parked
/// here.
#[cfg(not(feature = "async-asupersync"))]
pub fn block_on<F: Future>(future: F) -> F::Output {
    assert_not_in_main_thread_dispatch();
    async_io::block_on(future)
}

#[cfg(feature = "async-asupersync")]
pub fn block_on<F: Future>(future: F) -> F::Output {
    assert_not_in_main_thread_dispatch();
    ASUPERSYNC_RUNTIME.block_on(future)
}

/// Run an I/O-bound future to completion with the runtime's reactor actually
/// driving it.
///
/// `block_on` polls its future *directly* on the calling thread and merely
/// parks between wakeups; asupersync only services socket/timer readiness for
/// futures that live on the scheduler, so a future that performs network I/O
/// under plain `block_on` hangs forever the moment it has to wait for bytes
/// that arrive *after* it parks (e.g. a mux handshake reply over an SSH proxy).
/// The local-fast case is masked by readiness fast-paths, which is why it only
/// bites real remote connections.
///
/// `block_on_io` spawns the future as a scheduler-managed task (whose reactor
/// registrations *are* driven) and parks on a one-shot completion channel, so
/// I/O wakeups fire correctly without polling a runtime join handle. Use this
/// for a future that does socket/timer I/O on a dedicated blocking thread, such
/// as the mux client reader.
///
/// Unlike [`block_on`], this is safe to call on the main-thread spawn queue: the
/// spawned task runs on a *separate* runtime worker that drives it (and its I/O)
/// to completion independently, so parking the caller on the completion channel
/// cannot self-deadlock the GUI the way a directly-polled `block_on` would. A
/// caller still blocks until the I/O completes, so main-thread call sites must
/// remain short and exceptional; normal GUI RPCs use nonblocking admission.
///
/// The future MUST NOT depend on the calling thread making progress (e.g. it
/// must not block on `spawn_into_main_thread`), or it will deadlock when invoked
/// from the main thread. Mux client RPCs satisfy this: they are serviced by the
/// reader task on the runtime, not by the caller.
///
/// This function also MUST NOT be called recursively while a `block_on_io`
/// future (or its destructor) is executing. The private runtime has one worker;
/// parking that worker would prevent the nested task from ever running. That
/// context is detected synchronously and rejected with a panic instead of
/// hanging forever. Production callers are dedicated external OS threads.
#[cfg(feature = "async-asupersync")]
fn receive_block_on_io_outcome<T>(
    output_rx: &std::sync::mpsc::Receiver<std::thread::Result<T>>,
) -> T {
    match output_rx.recv() {
        Ok(Ok(output)) => output,
        Ok(Err(payload)) => std::panic::resume_unwind(payload),
        Err(_) => panic!("task was dropped or cancelled before completion"), // ubs:ignore - runtime shutdown panic
    }
}

#[cfg(feature = "async-asupersync")]
pub fn block_on_io<F>(future: F) -> F::Output
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    assert!(
        !is_in_block_on_io_task_poll(),
        "block_on_io cannot recursively park its sole runtime worker"
    );
    let (output_tx, output_rx) = std::sync::mpsc::sync_channel(1);

    // Catching here is strictly a cross-thread panic-transfer mechanism and
    // mirrors asupersync's own spawned-task boundary. The primary payload is
    // never inspected, logged as recovery, or polled a second time; the
    // blocked caller immediately resumes its original unwind. A pathological
    // second panic while destroying the same failed future is quarantined
    // below because running its destructor again cannot be made sound.
    let mut future = Box::pin(future);
    let _join_liveness_guard = ASUPERSYNC_RUNTIME.handle().spawn(async move {
        let poll_outcome = std::future::poll_fn(|cx| {
            let _worker_scope = enter_block_on_io_task_poll_scope();
            match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                future.as_mut().poll(cx)
            })) {
                Ok(Poll::Ready(output)) => Poll::Ready(Ok(output)),
                Ok(Poll::Pending) => Poll::Pending,
                Err(payload) => Poll::Ready(Err(payload)),
            }
        })
        .await;
        // Dispose all future-owned state before publishing completion, just as
        // asupersync does before it fills a JoinHandle's completion state. A
        // destructor panic is part of this cross-thread execution boundary too:
        // transfer it exactly instead of letting the sender disappear and
        // misreporting the outcome as task cancellation. If both polling and
        // destruction panic, preserve the primary poll panic and quarantine
        // the secondary payload without beginning a second unwind.
        let drop_outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _worker_scope = enter_block_on_io_task_poll_scope();
            drop(future);
        }));
        let outcome = match (poll_outcome, drop_outcome) {
            (Ok(output), Ok(())) => Ok(output),
            (Ok(output), Err(primary)) => {
                if let Err(secondary) =
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        let _worker_scope = enter_block_on_io_task_poll_scope();
                        drop(output);
                    }))
                {
                    // A second panic cannot replace the earlier execution
                    // failure. Quarantine its payload without invoking a
                    // potentially panicking destructor a second time.
                    std::mem::forget(secondary);
                }
                Err(primary)
            }
            (Err(payload), Ok(())) => Err(payload),
            (Err(primary), Err(secondary)) => {
                // Preserve the primary poll panic. The secondary destructor
                // payload cannot be safely dropped while retaining that exact
                // cross-thread identity.
                std::mem::forget(secondary);
                Err(primary)
            }
        };
        let _ = output_tx.send(outcome);
    });

    // A capacity-one standard channel parks this OS thread until the runtime
    // worker completes the task. Do not poll the JoinHandle here: asupersync's
    // block_on join path rechecks every millisecond while any runtime task is
    // live, multiplying idle CPU consumption by every connected mux client.
    receive_block_on_io_outcome(&output_rx)
}

/// Non-asupersync fallback: `async_io::block_on` already drives the global
/// async-io reactor (on its own reactor thread), so it is likewise safe to call
/// from the main thread.
#[cfg(not(feature = "async-asupersync"))]
pub fn block_on_io<F: Future>(future: F) -> F::Output {
    async_io::block_on(future)
}

const SIMPLE_EXECUTOR_TASK_CAPACITY: usize = 4_096;
const SIMPLE_EXECUTOR_ESTIMATED_BYTE_CAPACITY: usize = 64 * 1024 * 1024;
const SIMPLE_EXECUTOR_CRITICAL_TASK_RESERVE: usize = 512;
const SIMPLE_EXECUTOR_CRITICAL_ESTIMATED_BYTE_RESERVE: usize = 8 * 1024 * 1024;
const SIMPLE_EXECUTOR_HIGH_PRIORITY_BURST: usize = 16;
const SIMPLE_EXECUTOR_IDLE_POLL: Duration = Duration::from_millis(250);

lazy_static::lazy_static! {
    static ref MAIN_THREAD_SCHEDULER_IDENTITIES: MainThreadSchedulerIdentityAuthority =
        MainThreadSchedulerIdentityAuthority::new(
            NonZeroU64::new(1).expect("one is nonzero"),
            NonZeroU64::new(1).expect("one is nonzero"),
        );
}

/// Allocate one process-unique, nonwrapping main-thread scheduler identity.
///
/// Every scheduler implementation must draw from this shared authority.  A
/// GUI queue replacing a headless executor (or the reverse) must not be able
/// to reuse the retired queue/generation pair and make stale receipts appear
/// current again.
pub fn try_allocate_main_thread_scheduler_identity(
) -> std::result::Result<MainThreadSchedulerIdentity, MainThreadSchedulerIdentityExhausted> {
    MAIN_THREAD_SCHEDULER_IDENTITIES.try_allocate()
}

struct SimpleExecutorBoundedItem {
    func: SpawnFunc,
    enqueued_at: Instant,
    estimated_bytes: NonZeroUsize,
}

struct SimpleExecutorQueueState {
    admitted_high: VecDeque<SimpleExecutorBoundedItem>,
    admitted_low: VecDeque<SimpleExecutorBoundedItem>,
    #[cfg(any(test, feature = "test-support"))]
    legacy: VecDeque<SpawnFunc>,
    admitted_estimated_bytes: usize,
    high_priority_streak: usize,
    #[cfg(any(test, feature = "test-support"))]
    prefer_admitted: bool,
    retired: bool,
}

struct SimpleExecutorQueue {
    identity: MainThreadSchedulerIdentity,
    task_capacity: usize,
    estimated_byte_capacity: usize,
    state: Mutex<SimpleExecutorQueueState>,
    available: Condvar,
}

impl SimpleExecutorQueue {
    fn new(identity: MainThreadSchedulerIdentity, limits: MainThreadAdmissionLimits) -> Self {
        Self {
            identity,
            task_capacity: limits.task_capacity(),
            estimated_byte_capacity: limits.estimated_byte_capacity(),
            state: Mutex::new(SimpleExecutorQueueState {
                // Each lane can temporarily contain every admitted task, so
                // reserve each independently and keep the combined count
                // bounded by the shared task-lifetime authority.
                admitted_high: VecDeque::with_capacity(limits.task_capacity()),
                admitted_low: VecDeque::with_capacity(limits.task_capacity()),
                #[cfg(any(test, feature = "test-support"))]
                legacy: VecDeque::new(),
                admitted_estimated_bytes: 0,
                high_priority_streak: 0,
                #[cfg(any(test, feature = "test-support"))]
                prefer_admitted: true,
                retired: false,
            }),
            available: Condvar::new(),
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    fn enqueue_legacy(&self, func: SpawnFunc) {
        let mut state = lock_or_recover(&self.state);
        if state.retired {
            drop(state);
            drop(func);
            return;
        }
        state.legacy.push_back(func);
        drop(state);
        self.available.notify_one();
    }

    fn enqueue_admitted(
        &self,
        runnable: Runnable,
        admission: MainThreadAdmissionReceipt,
        high_priority: bool,
    ) -> MainThreadEnqueueReceipt {
        assert_eq!(
            (admission.queue_id, admission.scheduler_generation),
            (self.identity.queue_id, self.identity.scheduler_generation),
            "admitted runnable was sent to a different SimpleExecutor generation"
        );
        let enqueued_at = Instant::now();
        let estimated_bytes = admission.estimated_bytes;
        let mut state = lock_or_recover(&self.state);
        if state.retired {
            let depth = state
                .admitted_high
                .len()
                .checked_add(state.admitted_low.len())
                .expect("retired SimpleExecutor depth overflow");
            let snapshot_after_enqueue = MainThreadQueueSnapshot::new(
                depth,
                self.task_capacity,
                state.admitted_estimated_bytes,
                self.estimated_byte_capacity,
                None,
                true,
            )
            .expect("retired SimpleExecutor queue accounting must remain internally consistent");

            // Under the teardown barrier, previously polled parked local tasks
            // were already drained and cancelled on the owner thread before the queue
            // retired. A late spawn of an initial unpolled task arriving on a retired
            // queue is dropped here to release its permit cleanly.
            drop(state);
            drop(runnable);
            return MainThreadEnqueueReceipt {
                queue_id: admission.queue_id,
                scheduler_generation: admission.scheduler_generation,
                task_ticket: admission.task_ticket,
                enqueued_at,
                snapshot_after_enqueue,
            };
        }
        let depth = state
            .admitted_high
            .len()
            .checked_add(state.admitted_low.len())
            .and_then(|depth| depth.checked_add(1))
            .expect("admitted SimpleExecutor depth overflow");
        assert!(
            depth <= self.task_capacity,
            "admitted SimpleExecutor depth exceeded task-lifetime capacity"
        );
        let estimated_bytes_after = state
            .admitted_estimated_bytes
            .checked_add(estimated_bytes.get())
            .expect("admitted SimpleExecutor byte count overflow");
        assert!(
            estimated_bytes_after <= self.estimated_byte_capacity,
            "admitted SimpleExecutor bytes exceeded task-lifetime capacity"
        );

        let item = SimpleExecutorBoundedItem {
            func: Box::new(move || {
                runnable.run();
            }),
            enqueued_at,
            estimated_bytes,
        };
        if high_priority {
            state.admitted_high.push_back(item);
        } else {
            state.admitted_low.push_back(item);
        }
        state.admitted_estimated_bytes = estimated_bytes_after;
        let oldest_enqueued_at = match (state.admitted_high.front(), state.admitted_low.front()) {
            (Some(high), Some(low)) => Some(high.enqueued_at.min(low.enqueued_at)),
            (Some(high), None) => Some(high.enqueued_at),
            (None, Some(low)) => Some(low.enqueued_at),
            (None, None) => None,
        };
        let snapshot_after_enqueue = MainThreadQueueSnapshot::new(
            depth,
            self.task_capacity,
            estimated_bytes_after,
            self.estimated_byte_capacity,
            oldest_enqueued_at,
            false,
        )
        .expect("SimpleExecutor queue accounting must remain internally consistent");
        drop(state);
        self.available.notify_one();
        MainThreadEnqueueReceipt {
            queue_id: admission.queue_id,
            scheduler_generation: admission.scheduler_generation,
            task_ticket: admission.task_ticket,
            enqueued_at,
            snapshot_after_enqueue,
        }
    }

    fn snapshot(&self) -> MainThreadQueueSnapshot {
        let state = lock_or_recover(&self.state);
        let depth = state
            .admitted_high
            .len()
            .checked_add(state.admitted_low.len())
            .expect("admitted SimpleExecutor depth overflow");
        let oldest_enqueued_at = match (state.admitted_high.front(), state.admitted_low.front()) {
            (Some(high), Some(low)) => Some(high.enqueued_at.min(low.enqueued_at)),
            (Some(high), None) => Some(high.enqueued_at),
            (None, Some(low)) => Some(low.enqueued_at),
            (None, None) => None,
        };
        MainThreadQueueSnapshot::new(
            depth,
            self.task_capacity,
            state.admitted_estimated_bytes,
            self.estimated_byte_capacity,
            oldest_enqueued_at,
            false,
        )
        .expect("SimpleExecutor queue accounting must remain internally consistent")
    }

    fn pop_admitted_locked(
        state: &mut SimpleExecutorQueueState,
    ) -> Option<SimpleExecutorBoundedItem> {
        let take_high = !state.admitted_high.is_empty()
            && (state.admitted_low.is_empty()
                || state.high_priority_streak < SIMPLE_EXECUTOR_HIGH_PRIORITY_BURST);
        let item = if take_high {
            state.high_priority_streak = state.high_priority_streak.saturating_add(1);
            state.admitted_high.pop_front()
        } else {
            state.high_priority_streak = 0;
            state.admitted_low.pop_front()
        }?;
        state.admitted_estimated_bytes = state
            .admitted_estimated_bytes
            .checked_sub(item.estimated_bytes.get())
            .expect("admitted SimpleExecutor byte count underflow");
        Some(item)
    }

    #[cfg(any(test, feature = "test-support"))]
    fn pop_locked(state: &mut SimpleExecutorQueueState) -> Option<SpawnFunc> {
        let have_admitted = !state.admitted_high.is_empty() || !state.admitted_low.is_empty();
        let have_legacy = !state.legacy.is_empty();
        let take_admitted = have_admitted && (!have_legacy || state.prefer_admitted);
        let result = if take_admitted {
            Self::pop_admitted_locked(state).map(|item| item.func)
        } else {
            state.legacy.pop_front()
        };
        if have_admitted && have_legacy {
            state.prefer_admitted = !state.prefer_admitted;
        }
        result
    }

    #[cfg(not(any(test, feature = "test-support")))]
    fn pop_locked(state: &mut SimpleExecutorQueueState) -> Option<SpawnFunc> {
        Self::pop_admitted_locked(state).map(|item| item.func)
    }

    fn try_pop(&self) -> Option<SpawnFunc> {
        Self::pop_locked(&mut lock_or_recover(&self.state))
    }

    fn pop_until_idle_poll(&self) -> Option<SpawnFunc> {
        let mut state = lock_or_recover(&self.state);
        if let Some(func) = Self::pop_locked(&mut state) {
            return Some(func);
        }
        let (mut state, _) = self
            .available
            .wait_timeout(state, SIMPLE_EXECUTOR_IDLE_POLL)
            .unwrap_or_else(|poisoned| {
                self.state.clear_poison();
                poisoned.into_inner()
            });
        Self::pop_locked(&mut state)
    }

    fn drain_available(&self) -> Vec<SpawnFunc> {
        let mut state = lock_or_recover(&self.state);
        let mut drained = Vec::new();
        while let Some(func) = Self::pop_locked(&mut state) {
            drained.push(func);
        }
        drained
    }

    fn wait_for_incoming(&self) {
        let state = lock_or_recover(&self.state);
        let _ = self.available.wait_timeout(state, Duration::from_millis(5));
    }

    fn retire_and_drain(&self) -> Vec<SpawnFunc> {
        let mut state = lock_or_recover(&self.state);
        state.retired = true;
        let mut drained = Vec::new();
        while let Some(func) = Self::pop_locked(&mut state) {
            drained.push(func);
        }
        drop(state);
        self.available.notify_all();
        drained
    }
}

#[cfg(feature = "async-asupersync")]
struct SimpleExecutorIo {
    context: asupersync::Cx,
    // Keep the driver alive until all owner-thread tasks and registrations
    // have retired. A dedicated worker must keep polling while tick parks.
    _runtime: asupersync::runtime::Runtime,
}

pub struct SimpleExecutor {
    queue: Arc<SimpleExecutorQueue>,
    binding: Arc<MainThreadSchedulerBinding>,
    owner_thread: ThreadId,
    // A SimpleExecutor may queue `spawn_local` futures. Moving the owner to
    // another thread would make polling or cancellation happen on the wrong
    // thread, so preserve that contract in the type system.
    _owner_affinity: std::marker::PhantomData<std::rc::Rc<()>>,
    #[cfg(feature = "async-asupersync")]
    io: Option<SimpleExecutorIo>,
}

impl Default for SimpleExecutor {
    fn default() -> Self {
        Self::new()
    }
}

impl SimpleExecutor {
    /// Own a reactor for headless dispatch while polling local tasks only on
    /// this executor's owner thread. Existing ambient authority is preserved.
    #[cfg(feature = "async-asupersync")]
    pub fn with_io_runtime() -> Result<Self> {
        let runtime = asupersync::runtime::RuntimeBuilder::new()
            .worker_threads(1)
            .build()?;
        let context = runtime.request_cx_with_budget(asupersync::types::Budget::INFINITE);
        let mut executor = Self::new();
        executor.io = Some(SimpleExecutorIo {
            context,
            _runtime: runtime,
        });
        Ok(executor)
    }

    pub fn new() -> Self {
        let limits = MainThreadAdmissionLimits::new(
            SIMPLE_EXECUTOR_TASK_CAPACITY,
            SIMPLE_EXECUTOR_ESTIMATED_BYTE_CAPACITY,
            SIMPLE_EXECUTOR_CRITICAL_TASK_RESERVE,
            SIMPLE_EXECUTOR_CRITICAL_ESTIMATED_BYTE_RESERVE,
        )
        .expect("SimpleExecutor limits are valid");
        Self::try_with_limits(limits)
            .expect("SimpleExecutor scheduler identity authority exhausted")
    }

    pub fn try_with_limits(
        limits: MainThreadAdmissionLimits,
    ) -> std::result::Result<Self, MainThreadSchedulerIdentityExhausted> {
        let identity = try_allocate_main_thread_scheduler_identity()?;
        let queue = Arc::new(SimpleExecutorQueue::new(identity, limits));

        #[cfg(any(test, feature = "test-support"))]
        {
            let legacy_high = Arc::clone(&queue);
            let legacy_low = Arc::clone(&queue);
            set_schedulers(
                Box::new(move |task| {
                    legacy_high.enqueue_legacy(Box::new(move || {
                        task.run();
                    }));
                }),
                Box::new(move |task| {
                    legacy_low.enqueue_legacy(Box::new(move || {
                        task.run();
                    }));
                }),
            );
        }
        let admitted_high = Arc::clone(&queue);
        let admitted_low = Arc::clone(&queue);
        let binding = Arc::new(MainThreadSchedulerBinding::new(
            identity,
            limits,
            Box::new(move |runnable, admission| {
                admitted_high.enqueue_admitted(runnable, admission, true)
            }),
            Box::new(move |runnable, admission| {
                admitted_low.enqueue_admitted(runnable, admission, false)
            }),
        ));
        set_bounded_main_thread_scheduler(Arc::clone(&binding));
        Ok(Self {
            queue,
            binding,
            owner_thread: std::thread::current().id(),
            _owner_affinity: std::marker::PhantomData,
            #[cfg(feature = "async-asupersync")]
            io: None,
        })
    }

    #[must_use]
    pub fn scheduler_identity(&self) -> MainThreadSchedulerIdentity {
        self.binding.identity()
    }

    #[must_use]
    pub fn admission_snapshot(&self) -> MainThreadAdmissionSnapshot {
        self.binding.admission_snapshot()
    }

    #[must_use]
    pub fn queue_snapshot(&self) -> MainThreadQueueSnapshot {
        let mut snapshot = self.queue.snapshot();
        snapshot.retired = self.binding.is_retired();
        snapshot
    }

    fn ensure_owner_thread(&self) -> anyhow::Result<()> {
        let current = std::thread::current().id();
        anyhow::ensure!(
            current == self.owner_thread,
            "SimpleExecutor may only run or drop local tasks on its owner thread"
        );
        Ok(())
    }

    pub fn tick(&self) -> anyhow::Result<()> {
        self.ensure_owner_thread()?;
        if let Some(func) = self.queue.pop_until_idle_poll() {
            self.run_callback(func);
        }
        Ok(())
    }

    /// Run one queued callback without waiting for work to arrive.
    ///
    /// Queued local runnables are owner-thread-affine. The executor type cannot
    /// move to another thread, and dropping it cancels any callbacks that were
    /// not explicitly drained here.
    pub fn try_tick(&self) -> anyhow::Result<bool> {
        self.ensure_owner_thread()?;
        if let Some(func) = self.queue.try_pop() {
            self.run_callback(func);
            Ok(true)
        } else {
            Ok(false)
        }
    }

    fn run_callback(&self, func: SpawnFunc) {
        #[cfg(feature = "async-asupersync")]
        let _context = self.io.as_ref().and_then(|io| {
            if asupersync::Cx::current().is_none() {
                Some(asupersync::Cx::set_current(Some(io.context.clone())))
            } else {
                None
            }
        });
        func();
    }
}

impl Drop for SimpleExecutor {
    fn drop(&mut self) {
        // Step 1: Retire the binding admission so no new permits can be reserved.
        self.binding.retire();

        // Step 2: Transition registry to Draining and wake all registered parked tasks while
        // the queue remains open. Tasks registered during draining already have their initial
        // runnable queued, so they need no wake-all replay.
        let wakers = self.binding.start_draining();
        for w in wakers {
            w.wake();
        }

        // Step 3: Drain and drop runnables on the owner thread until the spawned
        // task map is empty. If an off-thread wake callback is in transit, wait on
        // the queue condvar for the incoming enqueue.
        let remaining = loop {
            if let Some(remaining) = self.binding.try_close_and_drain(&self.queue) {
                break remaining;
            }
            let drained = self.queue.drain_available();
            if drained.is_empty() {
                self.queue.wait_for_incoming();
            } else {
                for func in drained {
                    drop(func);
                }
            }
        };

        // Empty detection and closure share the registration lock: a pre-admitted
        // producer either joins the drain or observes Closed and cancels its own
        // unpolled runnable. No producer can register between those decisions.
        for func in remaining {
            drop(func);
        }
    }
}

#[derive(Default)]
struct ScopedExecutorQueueState {
    queued: HashMap<NonZeroU64, (Instant, usize)>,
    estimated_bytes: usize,
}

struct ScopedExecutorQueue {
    executor: Weak<Executor<'static>>,
    identity: MainThreadSchedulerIdentity,
    limits: MainThreadAdmissionLimits,
    state: Mutex<ScopedExecutorQueueState>,
}

impl ScopedExecutorQueue {
    fn new(
        executor: &Arc<Executor<'static>>,
        identity: MainThreadSchedulerIdentity,
        limits: MainThreadAdmissionLimits,
    ) -> Self {
        Self {
            executor: Arc::downgrade(executor),
            identity,
            limits,
            state: Mutex::new(ScopedExecutorQueueState {
                queued: HashMap::with_capacity(limits.task_capacity()),
                estimated_bytes: 0,
            }),
        }
    }

    fn enqueue(
        self: &Arc<Self>,
        runnable: Runnable,
        admission: MainThreadAdmissionReceipt,
    ) -> MainThreadEnqueueReceipt {
        assert_eq!(
            (admission.queue_id, admission.scheduler_generation),
            (self.identity.queue_id, self.identity.scheduler_generation),
            "admitted runnable was sent to a different ScopedExecutor generation"
        );
        let enqueued_at = Instant::now();
        let Some(executor) = self.executor.upgrade() else {
            // The outer scope retires its binding before dropping the executor.
            // A waker already owned by a cancelled task may race that teardown;
            // dropping its inert runnable is the exact absorbing action. It must
            // not panic on the arbitrary thread that delivered the stale wake.
            drop(runnable);
            return MainThreadEnqueueReceipt {
                queue_id: admission.queue_id,
                scheduler_generation: admission.scheduler_generation,
                task_ticket: admission.task_ticket,
                enqueued_at,
                snapshot_after_enqueue: MainThreadQueueSnapshot::new(
                    0,
                    self.limits.task_capacity(),
                    0,
                    self.limits.estimated_byte_capacity(),
                    None,
                    true,
                )
                .expect("retired ScopedExecutor queue snapshot is valid"),
            };
        };
        let estimated_bytes = admission.estimated_bytes.get();
        let mut state = lock_or_recover(&self.state);
        let previous = state
            .queued
            .insert(admission.task_ticket, (enqueued_at, estimated_bytes));
        assert!(
            previous.is_none(),
            "one ScopedExecutor task ticket was enqueued more than once"
        );
        state.estimated_bytes = state
            .estimated_bytes
            .checked_add(estimated_bytes)
            .expect("ScopedExecutor queued byte count overflow");
        let oldest_enqueued_at = state.queued.values().map(|(queued_at, _)| *queued_at).min();
        let snapshot_after_enqueue = MainThreadQueueSnapshot::new(
            state.queued.len(),
            self.limits.task_capacity(),
            state.estimated_bytes,
            self.limits.estimated_byte_capacity(),
            oldest_enqueued_at,
            false,
        )
        .expect("ScopedExecutor queue accounting must remain internally consistent");
        drop(state);

        let queue = Arc::clone(self);
        executor
            .spawn(async move {
                queue.dequeue(admission.task_ticket, estimated_bytes);
                let _ = runnable.run();
            })
            .detach();

        MainThreadEnqueueReceipt {
            queue_id: admission.queue_id,
            scheduler_generation: admission.scheduler_generation,
            task_ticket: admission.task_ticket,
            enqueued_at,
            snapshot_after_enqueue,
        }
    }

    fn dequeue(&self, task_ticket: NonZeroU64, estimated_bytes: usize) {
        let mut state = lock_or_recover(&self.state);
        let removed = state
            .queued
            .remove(&task_ticket)
            .expect("ScopedExecutor runnable dequeued without queue authority");
        assert_eq!(
            removed.1, estimated_bytes,
            "ScopedExecutor runnable byte authority changed while queued"
        );
        state.estimated_bytes = state
            .estimated_bytes
            .checked_sub(estimated_bytes)
            .expect("ScopedExecutor queued byte count underflow");
    }
}

#[derive(Default)]
struct ScopedExecutorRegistry {
    executor: Option<Arc<Executor<'static>>>,
    binding: Option<Arc<MainThreadSchedulerBinding>>,
    owner: Option<ThreadId>,
    depth: usize,
}

pub struct ScopedExecutor {
    executor: Option<Arc<Executor<'static>>>,
    owner: ThreadId,
}

impl Default for ScopedExecutor {
    fn default() -> Self {
        Self::new()
    }
}

impl ScopedExecutor {
    pub fn new() -> Self {
        let owner = std::thread::current().id();
        let mut registry = lock_or_recover(&SCOPED_EXECUTOR);
        loop {
            match (&registry.executor, registry.owner.as_ref()) {
                (Some(executor), Some(current_owner)) if current_owner == &owner => {
                    assert!(
                        registry.binding.is_some(),
                        "scoped executor registry lost its bounded scheduler binding"
                    );
                    let executor = Arc::clone(executor);
                    registry.depth = registry
                        .depth
                        .checked_add(1)
                        .expect("scoped executor nesting depth overflow");
                    return Self {
                        executor: Some(executor),
                        owner,
                    };
                }
                (Some(_), Some(_)) => {
                    registry =
                        SCOPED_EXECUTOR_AVAILABLE
                            .wait(registry)
                            .unwrap_or_else(|poisoned| {
                                SCOPED_EXECUTOR.clear_poison();
                                poisoned.into_inner()
                            });
                }
                (None, None) => {
                    assert!(
                        registry.binding.is_none(),
                        "scoped executor registry retained a binding without an executor"
                    );
                    let executor = Arc::new(Executor::new());
                    let limits = MainThreadAdmissionLimits::new(
                        SIMPLE_EXECUTOR_TASK_CAPACITY,
                        SIMPLE_EXECUTOR_ESTIMATED_BYTE_CAPACITY,
                        SIMPLE_EXECUTOR_CRITICAL_TASK_RESERVE,
                        SIMPLE_EXECUTOR_CRITICAL_ESTIMATED_BYTE_RESERVE,
                    )
                    .expect("ScopedExecutor limits are valid");
                    let identity = try_allocate_main_thread_scheduler_identity()
                        .expect("ScopedExecutor scheduler identity authority exhausted");
                    let queue = Arc::new(ScopedExecutorQueue::new(&executor, identity, limits));
                    let high_queue = Arc::clone(&queue);
                    let low_queue = Arc::clone(&queue);
                    let binding = Arc::new(MainThreadSchedulerBinding::new(
                        identity,
                        limits,
                        Box::new(move |runnable, admission| {
                            high_queue.enqueue(runnable, admission)
                        }),
                        Box::new(move |runnable, admission| low_queue.enqueue(runnable, admission)),
                    ));
                    registry.executor = Some(Arc::clone(&executor));
                    registry.binding = Some(binding);
                    registry.owner = Some(owner);
                    registry.depth = 1;
                    return Self {
                        executor: Some(executor),
                        owner,
                    };
                }
                _ => {
                    panic!("scoped executor registry entered an inconsistent state");
                }
            }
        }
    }

    pub async fn run<T>(&self, future: impl Future<Output = T>) -> T {
        self.executor
            .as_ref()
            .expect("ScopedExecutor::run called after executor release")
            .run(future)
            .await
    }
}

impl Drop for ScopedExecutor {
    fn drop(&mut self) {
        let Some(executor) = self.executor.take() else {
            return;
        };
        let registered = {
            let mut registry = lock_or_recover(&SCOPED_EXECUTOR);
            assert_eq!(
                registry.owner.as_ref(),
                Some(&self.owner),
                "scoped executor dropped without owning the registry"
            );
            assert!(
                registry
                    .executor
                    .as_ref()
                    .is_some_and(|registered| Arc::ptr_eq(registered, &executor)),
                "scoped executor dropped after its registry entry was replaced"
            );
            registry.depth = registry
                .depth
                .checked_sub(1)
                .expect("scoped executor nesting depth underflow");
            if registry.depth == 0 {
                registry.owner = None;
                let registered = registry
                    .executor
                    .take()
                    .expect("outermost scoped executor release lost its registered executor");
                let binding = registry
                    .binding
                    .take()
                    .expect("outermost scoped executor release lost its bounded scheduler binding");
                Some((registered, binding))
            } else {
                None
            }
        };

        // The executor and binding own detached futures and wake callbacks
        // whose destructors may query this registry. Retire and drop them
        // outside the mutex, and only then admit another thread's scope;
        // otherwise a destructor could dispatch into an unrelated replacement
        // executor.
        let released_registry = registered.is_some();
        if let Some((registered, binding)) = registered {
            binding.retire();
            drop(binding);
            drop(registered);
        }
        drop(executor);
        if released_registry {
            SCOPED_EXECUTOR_AVAILABLE.notify_one();
        }
    }
}

#[cfg(test)]
mod tests {
    #[cfg(all(unix, feature = "async-asupersync"))]
    #[test]
    fn admitted_background_io_wakes_on_delayed_socket_readiness() {
        use std::io::{Read, Write};
        use std::os::unix::net::UnixStream;
        use std::task::Poll;
        use std::time::Duration;

        let _lock = TEST_LOCK.lock().unwrap();
        let (mut reader, mut writer) = UnixStream::pair().unwrap();
        reader.set_nonblocking(true).unwrap();
        let (armed_tx, armed_rx) = std::sync::mpsc::sync_channel(1);
        let (done_tx, done_rx) = std::sync::mpsc::sync_channel(1);
        super::try_reserve_background_task(1024)
            .unwrap()
            .spawn_io(async move {
                let mut registration = None;
                let mut armed_tx = Some(armed_tx);
                std::future::poll_fn(|task_cx| {
                    let mut byte = [0];
                    match reader.read(&mut byte) {
                        Ok(1) => {
                            assert_eq!(byte, [b'x']);
                            registration.take();
                            Poll::Ready(())
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            if registration.is_none() {
                                let cx =
                                    asupersync::Cx::current().expect("managed I/O task context");
                                registration = Some(
                                    cx.register_io(
                                        &reader,
                                        asupersync::runtime::Interest::READABLE,
                                    )
                                    .unwrap(),
                                );
                            }
                            assert!(
                                registration
                                    .as_ref()
                                    .unwrap()
                                    .update_waker(task_cx.waker().clone())
                            );
                            if let Some(sender) = armed_tx.take() {
                                sender.send(()).unwrap();
                            }
                            Poll::Pending
                        }
                        other => panic!("unexpected delayed socket read: {other:?}"),
                    }
                })
                .await;
                done_tx.send(()).unwrap();
            })
            .unwrap();
        armed_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("background task registered real readiness");
        assert!(matches!(
            done_rx.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Empty)
        ));
        writer.write_all(b"x").unwrap();
        // There is no caller polling loop or timer wake: the runtime reactor
        // must resume the admitted task after it has returned Pending.
        done_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("reactor resumed background I/O");
    }

    use super::*;
    use proptest::prelude::*;
    use std::sync::atomic::AtomicUsize;
    use std::sync::{Barrier, Mutex as StdMutex};
    use std::time::{Duration, Instant};

    // Serialize spawn tests that touch global scheduler state
    static TEST_LOCK: StdMutex<()> = StdMutex::new(());

    struct StoredWakerFuture {
        slot: Arc<StdMutex<Option<std::task::Waker>>>,
    }

    impl Future for StoredWakerFuture {
        type Output = ();

        fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
            *self.slot.lock().unwrap() = Some(cx.waker().clone());
            Poll::Pending
        }
    }

    fn admission_controller(
        task_capacity: usize,
        estimated_byte_capacity: usize,
        reserved_critical_tasks: usize,
        reserved_critical_estimated_bytes: usize,
    ) -> MainThreadAdmissionController {
        MainThreadAdmissionController::new(
            NonZeroU64::new(11).unwrap(),
            NonZeroU64::new(17).unwrap(),
            MainThreadAdmissionLimits::new(
                task_capacity,
                estimated_byte_capacity,
                reserved_critical_tasks,
                reserved_critical_estimated_bytes,
            )
            .unwrap(),
        )
    }

    #[test]
    fn first_party_main_thread_producers_require_explicit_admission() {
        fn scan_rust_sources(
            directory: &std::path::Path,
            scheduler_api: &std::path::Path,
            offenders: &mut Vec<std::path::PathBuf>,
        ) {
            let entries = std::fs::read_dir(directory)
                .unwrap_or_else(|error| panic!("read {}: {error}", directory.display()));
            for entry in entries {
                let entry = entry.unwrap_or_else(|error| {
                    panic!("read entry below {}: {error}", directory.display())
                });
                let source_path = entry.path();
                if source_path.is_dir() {
                    scan_rust_sources(&source_path, scheduler_api, offenders);
                    continue;
                }
                if source_path.extension().and_then(std::ffi::OsStr::to_str) != Some("rs")
                    || source_path == scheduler_api
                {
                    continue;
                }
                let source = std::fs::read_to_string(&source_path)
                    .unwrap_or_else(|error| panic!("read {}: {error}", source_path.display()));
                let executable = source
                    .lines()
                    .map(|line| line.split_once("//").map_or(line, |(code, _)| code))
                    .collect::<String>();
                let compact = executable
                    .chars()
                    .filter(|character| !character.is_ascii_whitespace())
                    .collect::<String>();
                if compact.contains("spawn_into_main_thread(")
                    || compact.contains("spawn_into_main_thread_with_low_priority(")
                    || compact.contains("promise::spawn::spawn(")
                    || compact.contains("promise::spawn::spawn_with_low_priority(")
                    || compact.contains("usepromise::spawn::spawn;")
                    || compact.contains("usepromise::spawn::spawnas")
                    || compact.contains("usepromise::spawn::spawn_with_low_priority;")
                    || compact.contains("usepromise::spawn::spawn_with_low_priorityas")
                    || compact
                        .split("usepromise::spawn::{")
                        .skip(1)
                        .any(|imports| {
                            imports.split('}').next().is_some_and(|names| {
                                names.split(',').any(|name| {
                                    name == "spawn"
                                        || name.starts_with("spawnas")
                                        || name == "spawn_with_low_priority"
                                        || name.starts_with("spawn_with_low_priorityas")
                                })
                            })
                        })
                {
                    offenders.push(source_path);
                }
            }
        }

        let manifest_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let workspace = manifest_dir
            .parent()
            .and_then(std::path::Path::parent)
            .expect("promise crate is nested under the workspace frankenterm directory");
        let scheduler_api = manifest_dir.join("src/spawn.rs");
        let mut offenders = Vec::new();
        scan_rust_sources(&workspace.join("crates"), &scheduler_api, &mut offenders);
        scan_rust_sources(
            &workspace.join("frankenterm"),
            &scheduler_api,
            &mut offenders,
        );
        offenders.sort();
        assert!(
            offenders.is_empty(),
            "first-party main-thread producers must reserve an explicit service class and byte budget before constructing work: {:#?}",
            offenders,
        );
    }

    #[test]
    fn unclassified_scheduler_api_is_absent_from_default_production_builds() {
        let source = include_str!("spawn.rs");
        let production = source
            .split_once("#[cfg(test)]\nmod tests {")
            .expect("spawn.rs must retain one explicit unit-test module")
            .0;
        let gate = "#[cfg(any(test, feature = \"test-support\"))]";
        for signature in [
            "pub type ScheduleFunc =",
            "pub fn set_schedulers(",
            "pub fn spawn_into_main_thread<",
            "pub fn spawn_into_main_thread_with_low_priority<",
            "pub fn spawn<F, R>(future: F)",
            "pub fn spawn_with_low_priority<F, R>(future: F)",
        ] {
            let offset = production
                .find(signature)
                .unwrap_or_else(|| panic!("missing retired API signature {}", signature));
            let preceding_line = production[..offset]
                .lines()
                .next_back()
                .expect("retired API signature must have a preceding gate")
                .trim();
            assert_eq!(
                preceding_line, gate,
                "retired API {signature} escaped the explicit test-support gate"
            );
        }

        let manifest_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let window_scheduler = manifest_dir
            .parent()
            .expect("promise and window are sibling crates")
            .join("window/src/spawn.rs");
        let window_source = std::fs::read_to_string(&window_scheduler)
            .unwrap_or_else(|error| panic!("read {}: {error}", window_scheduler.display()));
        assert!(
            !window_source.contains("promise::spawn::set_schedulers("),
            "the shipping window scheduler must publish only bounded admission authority"
        );
    }

    #[test]
    fn background_reservation_is_bounded_before_future_construction() {
        let _lock = lock_or_recover(&TEST_LOCK);
        assert!(matches!(
            try_reserve_background_task(0),
            Err(BackgroundSpawnError::ZeroEstimatedBytes)
        ));

        let mut reservations = Vec::with_capacity(BACKGROUND_TASK_CAPACITY);
        for _ in 0..BACKGROUND_TASK_CAPACITY {
            reservations.push(
                try_reserve_background_task(1)
                    .expect("each exact background task slot should reserve once"),
            );
        }
        assert!(matches!(
            try_reserve_background_task(1),
            Err(BackgroundSpawnError::TaskCapacityExhausted {
                active: BACKGROUND_TASK_CAPACITY,
                capacity: BACKGROUND_TASK_CAPACITY,
            })
        ));
        drop(reservations);
        assert!(try_reserve_background_task(1).is_ok());
    }

    #[test]
    fn reserved_background_future_runs_off_the_main_thread_queue() {
        let _lock = lock_or_recover(&TEST_LOCK);
        let reservation = try_reserve_background_task(4 * 1024)
            .expect("background I/O capacity should be available");
        let (tx, rx) = flume::bounded(1);
        reservation.spawn(async move {
            tx.send(std::thread::current().name().map(str::to_owned))
                .expect("test receiver should remain live");
        });
        let worker_name = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("background worker should poll the reserved future");
        assert_eq!(worker_name.as_deref(), Some("promise-background-io"));
    }

    /// What a thread at [`ASYNC_THREAD_QOS`] reads: the class it asked for
    /// and the base priority it actually runs at (macOS only).
    fn expected_async_thread_qos() -> (Option<procinfo::ThreadQos>, Option<i32>) {
        if cfg!(target_os = "macos") {
            (
                Some(ASYNC_THREAD_QOS),
                Some(ASYNC_THREAD_QOS.base_priority()),
            )
        } else {
            (None, None)
        }
    }

    /// ft-yccm0.6: the background executor's thread, where the GUI's
    /// pane-output and render-wake workers run, runs at user-initiated: the
    /// priority it actually gets, not only the class it asked for.
    #[test]
    fn background_futures_run_at_user_initiated_qos() {
        let _lock = lock_or_recover(&TEST_LOCK);
        let reservation = try_reserve_background_task(4 * 1024)
            .expect("background I/O capacity should be available");
        let (tx, rx) = flume::bounded(1);
        reservation.spawn(async move {
            tx.send((
                procinfo::current_thread_qos(),
                procinfo::current_thread_base_priority(),
            ))
            .expect("test receiver should remain live");
        });
        let observed = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("background worker should poll the reserved future");
        assert_eq!(observed, expected_async_thread_qos());
    }

    /// ft-yccm0.6: a promise runtime's worker is named after its runtime and
    /// runs at user-initiated. Checked on a private runtime built like the
    /// shared ones: a concurrent `block_on` borrows a shared runtime's
    /// worker, so a task spawned there may run on the borrower's thread.
    #[cfg(feature = "async-asupersync")]
    #[test]
    fn promise_runtime_workers_run_at_user_initiated_qos() {
        let runtime = promise_runtime_builder("promise-qos-test")
            .build()
            .expect("promise runtime");
        let (tx, rx) = flume::bounded(1);
        drop(runtime.handle().spawn(async move {
            tx.send((
                std::thread::current().name().map(str::to_owned),
                procinfo::current_thread_qos(),
                procinfo::current_thread_base_priority(),
            ))
            .expect("test receiver should remain live");
        }));
        let (name, qos, priority) = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("the runtime's worker should run the task");
        assert_eq!(name.as_deref(), Some("promise-qos-test-0"));
        assert_eq!((qos, priority), expected_async_thread_qos());
    }

    #[test]
    fn admission_limits_reject_zero_and_overcommitted_reserves() {
        assert_eq!(
            MainThreadAdmissionLimits::new(0, 1, 0, 0),
            Err(MainThreadAdmissionConfigError::ZeroTaskCapacity)
        );
        assert_eq!(
            MainThreadAdmissionLimits::new(1, 0, 0, 0),
            Err(MainThreadAdmissionConfigError::ZeroEstimatedByteCapacity)
        );
        assert_eq!(
            MainThreadAdmissionLimits::new(2, 8, 3, 0),
            Err(MainThreadAdmissionConfigError::TaskReserveExceedsCapacity {
                reserve: 3,
                capacity: 2,
            })
        );
        assert_eq!(
            MainThreadAdmissionLimits::new(2, 8, 0, 9),
            Err(
                MainThreadAdmissionConfigError::EstimatedByteReserveExceedsCapacity {
                    reserve: 9,
                    capacity: 8,
                }
            )
        );
    }

    #[test]
    fn scheduler_identity_authority_is_nonwrapping_and_exhaustion_is_mutation_free() {
        let authority = MainThreadSchedulerIdentityAuthority::new(
            NonZeroU64::new(u64::MAX).unwrap(),
            NonZeroU64::new(u64::MAX).unwrap(),
        );
        assert_eq!(
            authority.try_allocate().unwrap(),
            MainThreadSchedulerIdentity {
                queue_id: NonZeroU64::new(u64::MAX).unwrap(),
                scheduler_generation: NonZeroU64::new(u64::MAX).unwrap(),
            }
        );
        assert_eq!(
            authority.try_allocate(),
            Err(MainThreadSchedulerIdentityExhausted)
        );
        assert_eq!(
            authority.try_allocate(),
            Err(MainThreadSchedulerIdentityExhausted),
            "identity exhaustion must remain terminal without wrapping"
        );
    }

    #[test]
    fn process_scheduler_identity_authority_never_reuses_a_cross_executor_generation() {
        let first = try_allocate_main_thread_scheduler_identity().unwrap();
        let second = try_allocate_main_thread_scheduler_identity().unwrap();
        assert_ne!(first.queue_id, second.queue_id);
        assert_ne!(first.scheduler_generation, second.scheduler_generation);
    }

    #[test]
    fn admission_reserves_capacity_for_input_and_topology() {
        let controller = admission_controller(3, 30, 1, 10);
        let first = controller
            .try_admit(MainThreadServiceClass::Render, 10)
            .unwrap();
        let second = controller
            .try_admit(MainThreadServiceClass::Interactive, 10)
            .unwrap();
        assert!(matches!(
            controller.try_admit(MainThreadServiceClass::Background, 1),
            Err(MainThreadAdmissionError::TaskCapacityExhausted {
                active: 2,
                capacity: 2,
                service_class: MainThreadServiceClass::Background,
            })
        ));

        let critical = controller
            .try_admit(MainThreadServiceClass::Input, 10)
            .expect("critical input must consume the protected reserve");
        assert_eq!(controller.snapshot().active_tasks, 3);
        assert_eq!(controller.snapshot().active_estimated_bytes, 30);

        drop(second);
        let replacement = controller
            .try_admit(MainThreadServiceClass::Background, 10)
            .expect("releasing one general permit must restore one general slot");
        drop((first, critical, replacement));
        assert_eq!(
            controller.snapshot(),
            MainThreadAdmissionSnapshot {
                active_tasks: 0,
                active_estimated_bytes: 0,
                active_general_tasks: 0,
                active_general_estimated_bytes: 0,
                task_capacity: 3,
                estimated_byte_capacity: 30,
                retired: false,
            }
        );
    }

    #[test]
    fn admission_enforces_estimated_byte_reserve_independently() {
        let controller = admission_controller(8, 100, 0, 40);
        let general = controller
            .try_admit(MainThreadServiceClass::Render, 60)
            .unwrap();
        assert!(matches!(
            controller.try_admit(MainThreadServiceClass::Render, 1),
            Err(MainThreadAdmissionError::EstimatedByteCapacityExhausted {
                active: 60,
                requested: 1,
                capacity: 60,
                service_class: MainThreadServiceClass::Render,
            })
        ));
        let critical = controller
            .try_admit(MainThreadServiceClass::Topology, 40)
            .expect("topology work must retain the protected byte reserve");
        assert_eq!(controller.snapshot().active_estimated_bytes, 100);
        drop((general, critical));
        assert_eq!(controller.snapshot().active_estimated_bytes, 0);
    }

    #[test]
    fn admission_outcomes_preserve_retry_retirement_and_invalid_size_authority() {
        let controller = admission_controller(1, 16, 0, 0);
        let admitted = match controller.admit(MainThreadServiceClass::Interactive, 16) {
            MainThreadAdmissionOutcome::Admitted(permit) => permit,
            outcome => panic!("expected admitted outcome, got {:?}", outcome),
        };

        let full = match controller.admit(MainThreadServiceClass::Input, 1) {
            MainThreadAdmissionOutcome::RetryableFull(rejection) => rejection,
            outcome => panic!("expected retryable-full outcome, got {:?}", outcome),
        };
        assert_eq!(full.queue_id, admitted.receipt().queue_id);
        assert_eq!(
            full.scheduler_generation,
            admitted.receipt().scheduler_generation
        );
        assert_eq!(full.snapshot.active_tasks, 1);
        assert_eq!(full.requested_estimated_bytes, 1);

        drop(admitted);
        let invalid = match controller.admit(MainThreadServiceClass::Render, 0) {
            MainThreadAdmissionOutcome::InvalidSize(rejection) => rejection,
            outcome => panic!("expected invalid-size outcome, got {:?}", outcome),
        };
        assert_eq!(invalid.requested_estimated_bytes, 0);
        assert_eq!(invalid.snapshot.active_tasks, 0);

        controller.retire();
        let retired = match controller.admit(MainThreadServiceClass::Topology, 1) {
            MainThreadAdmissionOutcome::RetiredGeneration(rejection) => rejection,
            outcome => panic!("expected retired-generation outcome, got {:?}", outcome),
        };
        assert!(retired.snapshot.retired);
    }

    #[test]
    fn admission_distinguishes_permanent_service_size_from_transient_saturation() {
        let controller = admission_controller(8, 100, 0, 40);
        assert!(matches!(
            controller.admit(MainThreadServiceClass::Interactive, 61),
            MainThreadAdmissionOutcome::InvalidSize(_)
        ));
        let occupied = controller
            .try_admit(MainThreadServiceClass::Interactive, 40)
            .unwrap();
        assert!(matches!(
            controller.admit(MainThreadServiceClass::Interactive, 21),
            MainThreadAdmissionOutcome::RetryableFull(_)
        ));
        drop(occupied);
        let retried = controller
            .try_admit(MainThreadServiceClass::Interactive, 21)
            .unwrap();
        drop(retried);
        assert!(matches!(
            controller.admit(MainThreadServiceClass::Topology, 101),
            MainThreadAdmissionOutcome::InvalidSize(_)
        ));
        let no_general_slots = admission_controller(1, 100, 1, 0);
        assert!(matches!(
            no_general_slots.admit(MainThreadServiceClass::Interactive, 1),
            MainThreadAdmissionOutcome::InvalidSize(_)
        ));
        let full_slots = admission_controller(1, 100, 0, 40);
        let occupied = full_slots
            .try_admit(MainThreadServiceClass::Interactive, 1)
            .unwrap();
        assert!(matches!(
            full_slots.admit(MainThreadServiceClass::Interactive, 61),
            MainThreadAdmissionOutcome::InvalidSize(_)
        ));
        drop(occupied);
        assert_eq!(controller.snapshot().active_estimated_bytes, 0);
        assert_eq!(controller.snapshot().active_tasks, 0);
    }

    #[test]
    fn queue_snapshot_reports_oldest_age_without_underflow() {
        let before_enqueue = Instant::now();
        let enqueued_at = Instant::now();
        let snapshot = MainThreadQueueSnapshot {
            depth: 1,
            capacity: 4,
            estimated_bytes: 8,
            estimated_byte_capacity: 64,
            oldest_enqueued_at: Some(enqueued_at),
            retired: false,
        };

        assert_eq!(snapshot.oldest_age_at(before_enqueue), Some(Duration::ZERO));
        assert!(snapshot.oldest_age_at(Instant::now()).is_some());
        assert_eq!(
            MainThreadQueueSnapshot {
                oldest_enqueued_at: None,
                ..snapshot
            }
            .oldest_age_at(Instant::now()),
            None
        );
    }

    #[test]
    fn queue_snapshot_rejects_inconsistent_depth_bytes_and_oldest_time() {
        let now = Instant::now();
        assert!(matches!(
            MainThreadQueueSnapshot::new(1, 0, 1, 1, Some(now), false),
            Err(MainThreadQueueSnapshotError::ZeroCapacity)
        ));
        assert!(matches!(
            MainThreadQueueSnapshot::new(1, 1, 1, 0, Some(now), false),
            Err(MainThreadQueueSnapshotError::ZeroEstimatedByteCapacity)
        ));
        assert!(matches!(
            MainThreadQueueSnapshot::new(2, 1, 1, 1, Some(now), false),
            Err(MainThreadQueueSnapshotError::DepthExceedsCapacity {
                depth: 2,
                capacity: 1
            })
        ));
        assert!(matches!(
            MainThreadQueueSnapshot::new(1, 1, 2, 1, Some(now), false),
            Err(MainThreadQueueSnapshotError::EstimatedBytesExceedCapacity {
                estimated_bytes: 2,
                capacity: 1
            })
        ));
        assert!(matches!(
            MainThreadQueueSnapshot::new(0, 1, 0, 1, Some(now), false),
            Err(MainThreadQueueSnapshotError::OldestPresentForEmptyQueue)
        ));
        assert!(matches!(
            MainThreadQueueSnapshot::new(1, 1, 1, 1, None, false),
            Err(MainThreadQueueSnapshotError::OldestMissingForNonemptyQueue)
        ));
    }

    #[test]
    fn retired_generation_rejects_new_tasks_without_revoking_live_permits() {
        let controller = admission_controller(2, 32, 0, 0);
        let admitted = controller
            .try_admit(MainThreadServiceClass::Interactive, 8)
            .unwrap();
        let receipt = admitted.receipt();
        controller.retire();
        assert!(matches!(
            controller.try_admit(MainThreadServiceClass::Input, 8),
            Err(MainThreadAdmissionError::RetiredGeneration)
        ));
        assert_eq!(receipt.queue_id, NonZeroU64::new(11).unwrap());
        assert_eq!(receipt.scheduler_generation, NonZeroU64::new(17).unwrap());
        assert_eq!(controller.snapshot().active_tasks, 1);
        drop(admitted);
        assert_eq!(controller.snapshot().active_tasks, 0);
        assert!(controller.snapshot().retired);

        let replacement = MainThreadAdmissionController::new(
            NonZeroU64::new(11).unwrap(),
            NonZeroU64::new(18).unwrap(),
            MainThreadAdmissionLimits::new(2, 32, 0, 0).unwrap(),
        );
        assert!(replacement
            .try_admit(MainThreadServiceClass::Input, 8)
            .is_ok());
    }

    #[test]
    fn task_ticket_exhaustion_is_nonwrapping_and_mutation_free() {
        let controller = admission_controller(2, 32, 0, 0);
        lock_or_recover(&controller.inner.state).next_ticket = NonZeroU64::new(u64::MAX);

        let final_ticket = controller
            .try_admit(MainThreadServiceClass::Input, 8)
            .expect("the final nonzero ticket remains usable");
        assert_eq!(final_ticket.receipt().task_ticket.get(), u64::MAX);
        let before = controller.snapshot();
        assert!(matches!(
            controller.try_admit(MainThreadServiceClass::Input, 8),
            Err(MainThreadAdmissionError::TicketExhausted)
        ));
        assert_eq!(controller.snapshot(), before);
        drop(final_ticket);
        assert_eq!(controller.snapshot().active_tasks, 0);
    }

    #[test]
    fn admitted_future_holds_capacity_across_self_wake_and_releases_on_completion() {
        let controller = admission_controller(1, 64, 0, 0);
        let permit = controller
            .try_admit(MainThreadServiceClass::Interactive, 16)
            .unwrap();
        let polls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let polls_in_task = Arc::clone(&polls);
        let future = std::future::poll_fn(move |cx| {
            if polls_in_task.fetch_add(1, Ordering::SeqCst) == 0 {
                cx.waker().wake_by_ref();
                Poll::Pending
            } else {
                Poll::Ready(42)
            }
        });
        let (sender, receiver) = unbounded();
        let (runnable, task) = async_task::spawn(permit.bind(future), move |runnable| {
            sender.send(runnable).unwrap();
        });
        runnable.schedule();

        assert_eq!(controller.snapshot().active_tasks, 1);
        receiver.recv().unwrap().run();
        assert_eq!(
            controller.snapshot().active_tasks,
            1,
            "a self-wake must retain its task-lifetime permit between polls"
        );
        receiver.recv().unwrap().run();
        assert_eq!(controller.snapshot().active_tasks, 0);
        assert_eq!(block_on(task), 42);
        assert_eq!(polls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn dropping_scheduled_runnable_releases_cancelled_task_permit() {
        let controller = admission_controller(1, 64, 0, 0);
        let permit = controller
            .try_admit(MainThreadServiceClass::Background, 16)
            .unwrap();
        let dropped = Arc::new(AtomicBool::new(false));
        let dropped_in_task = Arc::clone(&dropped);
        struct DropFlag(Arc<AtomicBool>);
        impl Drop for DropFlag {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        let drop_flag = DropFlag(dropped_in_task);
        let future = async move {
            let _drop_flag = drop_flag;
            std::future::pending::<()>().await;
        };
        let (sender, receiver) = unbounded();
        let (runnable, task) = async_task::spawn(permit.bind(future), move |runnable| {
            sender.send(runnable).unwrap();
        });
        runnable.schedule();

        drop(receiver.recv().unwrap());
        assert!(dropped.load(Ordering::SeqCst));
        assert_eq!(controller.snapshot().active_tasks, 0);
        drop(task);
    }

    #[test]
    fn concurrent_admission_never_oversubscribes_task_capacity() {
        let controller = admission_controller(4, 4_096, 0, 0);
        let barrier = Arc::new(Barrier::new(17));
        let mut threads = Vec::new();
        for _ in 0..16 {
            let controller = controller.clone();
            let barrier = Arc::clone(&barrier);
            threads.push(std::thread::spawn(move || {
                barrier.wait();
                controller.try_admit(MainThreadServiceClass::Interactive, 1)
            }));
        }
        barrier.wait();

        let admitted = threads
            .into_iter()
            .filter_map(|thread| thread.join().unwrap().ok())
            .collect::<Vec<_>>();
        assert_eq!(admitted.len(), 4);
        assert_eq!(controller.snapshot().active_tasks, 4);
        drop(admitted);
        assert_eq!(controller.snapshot().active_tasks, 0);
    }

    #[test]
    fn panicking_admitted_future_releases_its_permit() {
        let controller = admission_controller(1, 64, 0, 0);
        let permit = controller
            .try_admit(MainThreadServiceClass::Interactive, 16)
            .unwrap();
        let (sender, receiver) = unbounded();
        let (runnable, task) = async_task::spawn(
            permit.bind(async {
                panic!("intentional admitted-future panic");
            }),
            move |runnable| sender.send(runnable).unwrap(),
        );
        runnable.schedule();

        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            receiver.recv().unwrap().run();
        }));
        assert!(result.is_err());
        assert_eq!(controller.snapshot().active_tasks, 0);
        drop(task);
    }

    proptest! {
        #[test]
        fn admission_accounting_matches_a_bounded_sequential_model(
            operations in prop::collection::vec(
                (any::<bool>(), 0_u8..5, 1_usize..80, any::<usize>()),
                0..256,
            )
        ) {
            let controller = admission_controller(8, 256, 2, 64);
            let mut held = Vec::new();
            let mut active_tasks = 0_usize;
            let mut active_bytes = 0_usize;
            let mut general_tasks = 0_usize;
            let mut general_bytes = 0_usize;

            for (admit, class_selector, estimated_bytes, removal_selector) in operations {
                if admit {
                    let service_class = match class_selector {
                        0 => MainThreadServiceClass::Input,
                        1 => MainThreadServiceClass::Topology,
                        2 => MainThreadServiceClass::Interactive,
                        3 => MainThreadServiceClass::Render,
                        _ => MainThreadServiceClass::Background,
                    };
                    let critical = service_class.is_correctness_critical();
                    let expected_admission = active_tasks < 8
                        && active_bytes
                            .checked_add(estimated_bytes)
                            .is_some_and(|bytes| bytes <= 256)
                        && (critical
                            || (general_tasks < 6
                                && general_bytes
                                    .checked_add(estimated_bytes)
                                    .is_some_and(|bytes| bytes <= 192)));
                    let result = controller.try_admit(service_class, estimated_bytes);
                    if expected_admission {
                        prop_assert!(result.is_ok());
                        held.push((result.unwrap(), service_class, estimated_bytes));
                        active_tasks += 1;
                        active_bytes += estimated_bytes;
                        if !critical {
                            general_tasks += 1;
                            general_bytes += estimated_bytes;
                        }
                    } else {
                        prop_assert!(result.is_err());
                    }
                } else if !held.is_empty() {
                    let index = removal_selector % held.len();
                    let (permit, service_class, estimated_bytes) = held.swap_remove(index);
                    drop(permit);
                    active_tasks -= 1;
                    active_bytes -= estimated_bytes;
                    if !service_class.is_correctness_critical() {
                        general_tasks -= 1;
                        general_bytes -= estimated_bytes;
                    }
                }

                let snapshot = controller.snapshot();
                prop_assert_eq!(snapshot.active_tasks, active_tasks);
                prop_assert_eq!(snapshot.active_estimated_bytes, active_bytes);
                prop_assert_eq!(snapshot.active_general_tasks, general_tasks);
                prop_assert_eq!(snapshot.active_general_estimated_bytes, general_bytes);
                prop_assert!(!snapshot.retired);
            }

            drop(held);
            prop_assert_eq!(controller.snapshot().active_tasks, 0);
            prop_assert_eq!(controller.snapshot().active_estimated_bytes, 0);
        }
    }

    #[test]
    fn block_on_ready_future() {
        let result = block_on(async { 42 });
        assert_eq!(result, 42);
    }

    #[test]
    fn block_on_with_async_computation() {
        let result = block_on(async {
            let a = 10;
            let b = 20;
            a + b
        });
        assert_eq!(result, 30);
    }

    #[test]
    fn block_on_with_result_type() {
        let result: anyhow::Result<i32> = block_on(async { Ok(99) });
        assert_eq!(result.unwrap(), 99);
    }

    #[test]
    fn block_on_with_string() {
        let result = block_on(async { String::from("hello async") });
        assert_eq!(result, "hello async");
    }

    #[test]
    fn sleep_waits_at_least_requested_duration() {
        let start = Instant::now();
        block_on(sleep(Duration::from_millis(5)));
        assert!(start.elapsed() >= Duration::from_millis(5));
    }

    #[test]
    fn sleep_zero_duration_completes() {
        block_on(sleep(Duration::ZERO));
    }

    /// ft-pmb68: a test's capturing or panicking scheduler, bound to its own
    /// thread, must not receive another thread's reservations, and must give
    /// its thread back to the previous scheduler when its guard drops.
    #[test]
    fn a_thread_binding_admits_only_its_own_threads_reservations() {
        let _lock = TEST_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        fn reservation_only_binding() -> Arc<MainThreadSchedulerBinding> {
            let limits = MainThreadAdmissionLimits::new(4, 1024, 0, 0).unwrap();
            let identity = try_allocate_main_thread_scheduler_identity().unwrap();
            Arc::new(MainThreadSchedulerBinding::new(
                identity,
                limits,
                Box::new(|_, _| unreachable!("this test only reserves")),
                Box::new(|_, _| unreachable!("this test only reserves")),
            ))
        }
        fn reserved_on() -> Option<MainThreadSchedulerIdentity> {
            match try_reserve_main_thread(MainThreadServiceClass::Interactive, 8) {
                MainThreadReservationOutcome::Reserved(reservation) => {
                    let receipt = reservation.admission_receipt();
                    Some(MainThreadSchedulerIdentity {
                        queue_id: receipt.queue_id,
                        scheduler_generation: receipt.scheduler_generation,
                    })
                }
                _ => None,
            }
        }
        fn reserved_on_another_thread() -> Option<MainThreadSchedulerIdentity> {
            std::thread::spawn(reserved_on).join().unwrap()
        }

        let global = SimpleExecutor::new();
        let global_identity = Some(global.scheduler_identity());
        assert_eq!(reserved_on(), global_identity);

        let outer = reservation_only_binding();
        let outer_guard = bind_main_thread_scheduler_on_current_thread(Arc::clone(&outer));
        assert_eq!(reserved_on(), Some(outer.identity()));
        assert_eq!(reserved_on_another_thread(), global_identity);

        let inner = reservation_only_binding();
        let inner_guard = bind_main_thread_scheduler_on_current_thread(Arc::clone(&inner));
        assert_eq!(reserved_on(), Some(inner.identity()));
        assert_eq!(reserved_on_another_thread(), global_identity);

        drop(inner_guard);
        assert!(inner.is_retired());
        assert!(!outer.is_retired());
        assert_eq!(reserved_on(), Some(outer.identity()));

        drop(outer_guard);
        assert!(outer.is_retired());
        assert!(!global.queue_snapshot().retired);
        assert_eq!(reserved_on(), global_identity);
    }

    #[test]
    fn scoped_executor_creates_and_drops() {
        let _lock = TEST_LOCK.lock().unwrap();
        {
            let _exec = ScopedExecutor::new();
            assert!(get_scoped().is_some());
        }
        // After drop, scoped executor is removed
        assert!(get_scoped().is_none());
    }

    #[test]
    fn scoped_executor_default() {
        let _lock = TEST_LOCK.lock().unwrap();
        {
            let _exec = ScopedExecutor::default();
            assert!(get_scoped().is_some());
        }
        assert!(get_scoped().is_none());
    }

    #[test]
    fn scoped_executor_runs_future() {
        let _lock = TEST_LOCK.lock().unwrap();
        let exec = ScopedExecutor::new();
        let result = block_on(exec.run(async { 123 }));
        assert_eq!(result, 123);
        drop(exec);
    }

    #[test]
    fn scoped_executor_spawn_into_main_thread() {
        let _lock = TEST_LOCK.lock().unwrap();
        let exec = ScopedExecutor::new();
        let task = spawn_into_main_thread(async { 456 });
        let result = block_on(exec.run(task));
        assert_eq!(result, 456);
        drop(exec);
    }

    #[test]
    fn scoped_executor_spawn_low_priority() {
        let _lock = TEST_LOCK.lock().unwrap();
        let exec = ScopedExecutor::new();
        let task = spawn_into_main_thread_with_low_priority(async { 789 });
        let result = block_on(exec.run(task));
        assert_eq!(result, 789);
        drop(exec);
    }

    #[test]
    fn scoped_executor_is_a_configured_scheduler() {
        let _lock = TEST_LOCK.lock().unwrap();
        let globally_configured = SCHEDULER_CONFIGURED.swap(false, Ordering::Relaxed);
        let exec = ScopedExecutor::new();

        assert!(is_scheduler_configured());

        drop(exec);
        SCHEDULER_CONFIGURED.store(globally_configured, Ordering::Relaxed);
    }

    #[test]
    fn scoped_executor_releases_registry_before_dropping_futures() {
        struct RegistryLockProbe(Arc<AtomicBool>);

        impl Drop for RegistryLockProbe {
            fn drop(&mut self) {
                self.0
                    .store(SCOPED_EXECUTOR.try_lock().is_ok(), Ordering::Release);
            }
        }

        let _lock = TEST_LOCK.lock().unwrap();
        let observed_unlocked_registry = Arc::new(AtomicBool::new(false));
        let probe = RegistryLockProbe(Arc::clone(&observed_unlocked_registry));
        let exec = ScopedExecutor::new();
        spawn_into_main_thread(async move {
            let _probe = probe;
            std::future::pending::<()>().await;
        })
        .detach();

        drop(exec);

        assert!(
            observed_unlocked_registry.load(Ordering::Acquire),
            "detached future destructors must run after the scoped-executor registry unlocks"
        );
    }

    #[test]
    fn concurrent_scoped_executors_do_not_replace_each_other() {
        let _lock = TEST_LOCK.lock().unwrap();
        let first = ScopedExecutor::new();
        let first_task = spawn_into_main_thread(async { 11 });
        let start = Arc::new(Barrier::new(2));
        let worker_start = Arc::clone(&start);
        let (acquired_tx, acquired_rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            worker_start.wait();
            let second = ScopedExecutor::new();
            acquired_tx
                .send(())
                .expect("test should observe the second scoped executor");
            let second_task = spawn_into_main_thread(async { 22 });
            let result = block_on(second.run(second_task));
            drop(second);
            result
        });

        start.wait();
        assert!(
            acquired_rx.recv_timeout(Duration::from_millis(50)).is_err(),
            "a concurrent scope must wait instead of replacing the active executor"
        );
        assert_eq!(block_on(first.run(first_task)), 11);
        drop(first);

        acquired_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("second scope should acquire the registry after release");
        assert_eq!(worker.join().expect("scoped-executor worker"), 22);
    }

    #[test]
    fn simple_executor_configures_scheduler() {
        let _lock = TEST_LOCK.lock().unwrap();
        let _exec = SimpleExecutor::new();
        assert!(is_scheduler_configured());
    }

    #[test]
    fn simple_executor_default() {
        let _lock = TEST_LOCK.lock().unwrap();
        let _exec = SimpleExecutor::default();
        assert!(is_scheduler_configured());
    }

    #[test]
    fn simple_executor_try_tick_is_nonblocking_and_drains_one_callback() {
        let _lock = TEST_LOCK.lock().unwrap();
        let exec = SimpleExecutor::new();
        assert!(!exec.try_tick().expect("empty queue remains connected"));

        let observed = Arc::new(AtomicBool::new(false));
        let observed_by_task = Arc::clone(&observed);
        let task = spawn_into_main_thread(async move {
            observed_by_task.store(true, Ordering::Release);
        });
        task.detach();

        assert!(exec.try_tick().expect("queued callback must run"));
        assert!(observed.load(Ordering::Acquire));
        assert!(!exec.try_tick().expect("drained queue remains connected"));
    }

    #[test]
    fn simple_executor_drop_cancels_queued_work_and_releases_capacity() {
        let _lock = TEST_LOCK.lock().unwrap();
        let accounting_errors_before = main_thread_admission_accounting_errors();
        let dropped = Arc::new(AtomicBool::new(false));
        let dropped_by_task = Arc::clone(&dropped);
        struct DropSignal(Arc<AtomicBool>);
        impl Drop for DropSignal {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Release);
            }
        }
        let signal = DropSignal(dropped_by_task);
        let exec = SimpleExecutor::new();
        let task = try_spawn_with_admission(MainThreadServiceClass::Input, 16, async move {
            let _signal = signal;
            std::future::pending::<()>().await;
        });
        let MainThreadSpawnOutcome::Spawned(task) = task else {
            panic!("fresh SimpleExecutor must admit bounded test work");
        };
        task.detach();
        assert_eq!(exec.queue_snapshot().depth, 1);

        drop(exec);

        assert!(dropped.load(Ordering::Acquire));
        assert_eq!(
            main_thread_admission_accounting_errors(),
            accounting_errors_before
        );
    }

    #[test]
    fn reserved_work_spawned_after_executor_drop_is_cancelled_before_enqueue() {
        let _lock = TEST_LOCK.lock().unwrap();
        let accounting_errors_before = main_thread_admission_accounting_errors();
        let exec = SimpleExecutor::new();
        let reservation = match try_reserve_main_thread(MainThreadServiceClass::Input, 16) {
            MainThreadReservationOutcome::Reserved(reservation) => reservation,
            rejected => panic!(
                "fresh SimpleExecutor must reserve test work: {:?}",
                rejected
            ),
        };
        let binding = Arc::clone(&reservation.binding);
        let dropped = Arc::new(AtomicBool::new(false));
        let dropped_by_task = Arc::clone(&dropped);
        struct DropSignal(Arc<AtomicBool>);
        impl Drop for DropSignal {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Release);
            }
        }
        let signal = DropSignal(dropped_by_task);

        drop(exec);
        let spawned = reservation.spawn_local(async move {
            let _signal = signal;
            std::future::pending::<()>().await;
        });

        assert!(
            spawned
                .initial_enqueue_receipt()
                .snapshot_after_enqueue
                .retired
        );
        assert!(dropped.load(Ordering::Acquire));
        drop(spawned);
        assert_eq!(binding.admission_snapshot().active_tasks, 0);
        assert_eq!(
            main_thread_admission_accounting_errors(),
            accounting_errors_before
        );
    }

    #[test]
    fn simple_executor_admitted_task_has_exact_queue_receipt_and_releases_capacity() {
        let _lock = TEST_LOCK.lock().unwrap();
        let exec =
            SimpleExecutor::try_with_limits(MainThreadAdmissionLimits::new(2, 64, 1, 16).unwrap())
                .unwrap();
        let spawned =
            match try_spawn_with_admission(MainThreadServiceClass::Input, 16, async { 42 }) {
                MainThreadSpawnOutcome::Spawned(spawned) => spawned,
                outcome => panic!("expected admitted spawn, got {:?}", outcome),
            };
        let admission = spawned.admission_receipt();
        let enqueue = spawned.initial_enqueue_receipt();
        assert_eq!(
            (admission.queue_id, admission.scheduler_generation),
            (
                exec.scheduler_identity().queue_id,
                exec.scheduler_identity().scheduler_generation,
            )
        );
        assert_eq!(enqueue.task_ticket, admission.task_ticket);
        assert_eq!(enqueue.snapshot_after_enqueue.depth, 1);
        assert_eq!(enqueue.snapshot_after_enqueue.capacity, 2);
        assert_eq!(exec.queue_snapshot(), enqueue.snapshot_after_enqueue);
        assert_eq!(exec.admission_snapshot().active_tasks, 1);

        let task = spawned.into_task();
        assert!(exec.try_tick().unwrap());
        assert_eq!(block_on(task), 42);
        assert_eq!(exec.queue_snapshot().depth, 0);
        assert_eq!(exec.admission_snapshot().active_tasks, 0);
    }

    #[test]
    fn simple_executor_rejects_before_task_creation_and_recovers_after_cancellation() {
        let _lock = TEST_LOCK.lock().unwrap();
        let exec =
            SimpleExecutor::try_with_limits(MainThreadAdmissionLimits::new(2, 16, 0, 0).unwrap())
                .unwrap();
        let first = match try_spawn_with_admission(
            MainThreadServiceClass::Interactive,
            8,
            std::future::pending::<()>(),
        ) {
            MainThreadSpawnOutcome::Spawned(spawned) => spawned,
            outcome => panic!("expected first admitted spawn, got {:?}", outcome),
        };
        let second = match try_spawn_with_admission(
            MainThreadServiceClass::Interactive,
            8,
            std::future::pending::<()>(),
        ) {
            MainThreadSpawnOutcome::Spawned(spawned) => spawned,
            outcome => panic!("expected second admitted spawn, got {:?}", outcome),
        };
        let rejected = match try_spawn_with_admission(MainThreadServiceClass::Input, 1, async {}) {
            MainThreadSpawnOutcome::RetryableFull(rejection) => rejection,
            outcome => panic!("expected retryable saturation, got {:?}", outcome),
        };
        assert_eq!(rejected.snapshot.active_tasks, 2);
        assert_eq!(exec.queue_snapshot().depth, 2);

        drop((first, second));
        assert!(exec.try_tick().unwrap());
        assert!(exec.try_tick().unwrap());
        assert_eq!(exec.queue_snapshot().depth, 0);
        assert_eq!(exec.admission_snapshot().active_tasks, 0);

        let recovered =
            match try_spawn_with_admission(MainThreadServiceClass::Input, 1, async { 7 }) {
                MainThreadSpawnOutcome::Spawned(spawned) => spawned,
                outcome => panic!("expected admission after cancellation, got {:?}", outcome),
            };
        let task = recovered.into_task();
        assert!(exec.try_tick().unwrap());
        assert_eq!(block_on(task), 7);
    }

    #[test]
    fn general_batch_fit_excludes_critical_reserves_without_admitting() {
        let _lock = TEST_LOCK.lock().unwrap();
        let exec =
            SimpleExecutor::try_with_limits(MainThreadAdmissionLimits::new(4, 32, 2, 16).unwrap())
                .unwrap();
        assert_eq!(main_thread_general_batch_fits(2, 16), Some(true));
        assert_eq!(main_thread_general_batch_fits(3, 16), Some(false));
        assert_eq!(main_thread_general_batch_fits(2, 17), Some(false));
        assert_eq!(exec.admission_snapshot().active_tasks, 0);
        assert_eq!(exec.admission_snapshot().active_estimated_bytes, 0);
    }

    #[test]
    fn two_phase_reservation_rejects_before_producer_state_is_constructed() {
        let _lock = TEST_LOCK.lock().unwrap();
        let exec =
            SimpleExecutor::try_with_limits(MainThreadAdmissionLimits::new(1, 16, 0, 0).unwrap())
                .unwrap();
        let occupying_reservation = match try_reserve_main_thread(MainThreadServiceClass::Input, 16)
        {
            MainThreadReservationOutcome::Reserved(reservation) => reservation,
            outcome => panic!("expected occupying reservation, got {:?}", outcome),
        };
        assert_eq!(main_thread_general_batch_fits(1, 16), Some(true));
        assert_eq!(main_thread_general_batch_fits(2, 16), Some(false));
        assert_eq!(main_thread_general_batch_fits(1, 17), Some(false));
        // Intrinsic fit ignores the occupying permit; actual admission below
        // must still reject before producer state is constructed.
        let producer_state_constructions = AtomicUsize::new(0);

        match try_reserve_main_thread(MainThreadServiceClass::Input, 1) {
            MainThreadReservationOutcome::Reserved(reservation) => {
                producer_state_constructions.fetch_add(1, Ordering::SeqCst);
                drop(reservation);
                panic!("saturated scheduler unexpectedly admitted producer state");
            }
            MainThreadReservationOutcome::RetryableFull(rejection) => {
                assert_eq!(rejection.snapshot.active_tasks, 1);
            }
            outcome => panic!("expected retryable saturation, got {:?}", outcome),
        }

        assert_eq!(producer_state_constructions.load(Ordering::SeqCst), 0);
        assert_eq!(exec.queue_snapshot().depth, 0);
        assert_eq!(exec.admission_snapshot().active_tasks, 1);
        drop(occupying_reservation);
        assert_eq!(exec.admission_snapshot().active_tasks, 0);
    }

    #[test]
    fn reserved_admission_handoffs_to_a_main_thread_local_future_without_a_second_slot() {
        let _lock = TEST_LOCK.lock().unwrap();
        let exec =
            SimpleExecutor::try_with_limits(MainThreadAdmissionLimits::new(1, 64, 0, 0).unwrap())
                .unwrap();
        let reservation = match try_reserve_main_thread(MainThreadServiceClass::Topology, 32) {
            MainThreadReservationOutcome::Reserved(reservation) => reservation,
            outcome => panic!("expected exact handoff reservation, got {:?}", outcome),
        };
        let main_thread = std::thread::current().id();
        let factory_ran = Arc::new(AtomicBool::new(false));
        let local_future_ran = Arc::new(AtomicBool::new(false));
        let factory_ran_in_task = Arc::clone(&factory_ran);
        let local_future_ran_in_task = Arc::clone(&local_future_ran);

        std::thread::spawn(move || {
            assert_ne!(std::thread::current().id(), main_thread);
            reservation
                .handoff_to_main_thread_local(move |reservation| {
                    assert_eq!(std::thread::current().id(), main_thread);
                    factory_ran_in_task.store(true, Ordering::Release);
                    reservation
                        .spawn_local(async move {
                            local_future_ran_in_task.store(true, Ordering::Release);
                        })
                        .detach();
                })
                .detach();
        })
        .join()
        .expect("background admission coordinator must not panic");

        assert_eq!(exec.admission_snapshot().active_tasks, 1);
        assert_eq!(exec.binding.registry.lock().unwrap().tasks.len(), 1);
        assert_eq!(exec.queue_snapshot().depth, 1);
        assert!(exec.try_tick().expect("bootstrap must be queued"));
        assert!(factory_ran.load(Ordering::Acquire));
        assert!(!local_future_ran.load(Ordering::Acquire));
        assert_eq!(
            exec.admission_snapshot().active_tasks,
            1,
            "the same task-lifetime permit must survive the handoff"
        );
        assert_eq!(
            exec.binding.registry.lock().unwrap().tasks.len(),
            1,
            "bootstrap cleanup must not unregister its local successor"
        );
        assert_eq!(exec.queue_snapshot().depth, 1);
        assert!(exec.try_tick().expect("local future must be queued"));
        assert!(local_future_ran.load(Ordering::Acquire));
        assert_eq!(exec.admission_snapshot().active_tasks, 0);
        assert_eq!(exec.queue_snapshot().depth, 0);
        assert!(exec.binding.registry.lock().unwrap().tasks.is_empty());
    }

    #[test]
    fn replacing_simple_executor_retires_exact_old_generation_without_revoking_live_task() {
        let _lock = TEST_LOCK.lock().unwrap();
        let old =
            SimpleExecutor::try_with_limits(MainThreadAdmissionLimits::new(1, 16, 0, 0).unwrap())
                .unwrap();
        let pending = match try_spawn_with_admission(
            MainThreadServiceClass::Input,
            8,
            std::future::pending::<()>(),
        ) {
            MainThreadSpawnOutcome::Spawned(spawned) => spawned,
            outcome => panic!("expected old-generation admission, got {:?}", outcome),
        };
        let old_identity = old.scheduler_identity();
        assert!(!old.queue_snapshot().retired);

        let replacement =
            SimpleExecutor::try_with_limits(MainThreadAdmissionLimits::new(1, 16, 0, 0).unwrap())
                .unwrap();
        assert_ne!(replacement.scheduler_identity(), old_identity);
        assert!(old.admission_snapshot().retired);
        assert!(old.queue_snapshot().retired);
        assert_eq!(old.admission_snapshot().active_tasks, 1);

        drop(pending);
        assert!(old.try_tick().unwrap());
        assert_eq!(old.queue_snapshot().depth, 0);
        assert_eq!(old.admission_snapshot().active_tasks, 0);
        assert_eq!(replacement.queue_snapshot().depth, 0);
        assert!(!replacement.queue_snapshot().retired);
    }

    /// A waker firing from another thread after the generation retired used to
    /// drop the local runnable on that thread and abort the process. Under eager
    /// teardown, parked tasks are cancelled on the owner thread before retirement,
    /// so subsequent off-thread wakes are inert and release zero additional permits.
    #[test]
    fn retired_generation_wake_from_another_thread_does_not_drop_local_runnable_off_thread() {
        use std::future::Future;
        use std::pin::Pin;
        use std::task::{Context, Poll, Waker};

        struct ExposeWaker(Arc<StdMutex<Option<Waker>>>);
        impl Future for ExposeWaker {
            type Output = ();
            fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
                *self.0.lock().unwrap() = Some(cx.waker().clone());
                Poll::Pending
            }
        }

        let _lock = TEST_LOCK.lock().unwrap();
        let old =
            SimpleExecutor::try_with_limits(MainThreadAdmissionLimits::new(1, 16, 0, 0).unwrap())
                .unwrap();
        let old_binding = capture_bounded_main_thread_scheduler().unwrap();
        let waker_slot = Arc::new(StdMutex::new(None));
        let reservation = match try_reserve_main_thread(MainThreadServiceClass::Interactive, 8) {
            MainThreadReservationOutcome::Reserved(reservation) => reservation,
            outcome => panic!("expected a reserved admission, got {:?}", outcome),
        };
        let task = reservation.spawn_local(ExposeWaker(Arc::clone(&waker_slot)));
        assert!(old.try_tick().unwrap(), "first poll registers the waker");
        let waker = waker_slot
            .lock()
            .unwrap()
            .clone()
            .expect("the future must have captured its waker");

        // Dropping the executor eagerly wakes and drains all registered parked tasks,
        // cancelling their payloads on the owner thread before retirement completes.
        drop(old);

        assert_eq!(
            old_binding.admission_snapshot().active_tasks,
            0,
            "parked task must be eagerly cancelled and permit released upon executor drop"
        );

        // Firing the waker from another thread after teardown must not panic, leak, or revive tasks.
        std::thread::spawn(move || waker.wake())
            .join()
            .expect("waking a retired-generation local task from another thread must not panic");

        assert_eq!(
            old_binding.admission_snapshot().active_tasks,
            0,
            "active tasks must remain zero after post-teardown off-thread wake"
        );
        task.detach();
    }

    /// Regression test for self-deadlock when a task is woken while a caller
    /// lock (such as channel state or notification mutex) is held during
    /// teardown.
    ///
    /// When closing a channel or notifying an event listener, the caller holds
    /// an internal mutex and wakes parked tasks. If waking synchronously drops
    /// the runnable or if teardown drops the task future while that same caller
    /// mutex is held, the future's destructor (e.g. unregistering an event listener)
    /// attempts to re-acquire the caller mutex, resulting in self-deadlock.
    ///
    /// Verified invariants:
    /// 1. Eager cancellation wakes and drops parked tasks cleanly on the owner
    ///    thread outside caller locks.
    /// 2. Post-retirement wake callbacks are enqueue-only and never drop futures
    ///    synchronously within the wake path.
    #[test]
    fn retired_generation_wake_on_owner_thread_does_not_deadlock_on_caller_mutex() {
        use std::future::Future;
        use std::pin::Pin;
        use std::sync::atomic::AtomicBool;
        use std::sync::Mutex as StdMutex;
        use std::task::{Context, Poll, Waker};

        let _lock = TEST_LOCK.lock().unwrap();

        let caller_mutex = Arc::new(StdMutex::new(()));
        let caller_mutex_clone = Arc::clone(&caller_mutex);

        struct DeadlockProneFuture {
            mutex: Arc<StdMutex<()>>,
            waker_slot: Arc<StdMutex<Option<Waker>>>,
            dropped: Arc<AtomicBool>,
        }

        impl Future for DeadlockProneFuture {
            type Output = ();
            fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
                *self.waker_slot.lock().unwrap() = Some(cx.waker().clone());
                Poll::Pending
            }
        }

        impl Drop for DeadlockProneFuture {
            fn drop(&mut self) {
                // Mimics EventListener::drop calling remove() on the caller's mutex
                let _guard = self.mutex.lock().unwrap();
                self.dropped.store(true, Ordering::Release);
            }
        }

        let executor =
            SimpleExecutor::try_with_limits(MainThreadAdmissionLimits::new(2, 64, 0, 0).unwrap())
                .unwrap();
        let waker_slot = Arc::new(StdMutex::new(None));
        let dropped = Arc::new(AtomicBool::new(false));

        let reservation = match try_reserve_main_thread(MainThreadServiceClass::Interactive, 16) {
            MainThreadReservationOutcome::Reserved(reservation) => reservation,
            outcome => panic!("expected reserved admission, got {:?}", outcome),
        };

        let task = reservation.spawn_local(DeadlockProneFuture {
            mutex: caller_mutex_clone,
            waker_slot: Arc::clone(&waker_slot),
            dropped: Arc::clone(&dropped),
        });

        assert!(
            executor.try_tick().unwrap(),
            "first poll registers the waker"
        );
        let waker = waker_slot
            .lock()
            .unwrap()
            .clone()
            .expect("future captured waker");

        // Retire the executor. Eager cancellation wakes and drops parked tasks!
        drop(executor);

        assert!(
            dropped.load(Ordering::Acquire),
            "SimpleExecutor drop must eagerly cancel and drop parked local tasks"
        );

        // Now test racing wake while caller mutex is held:
        // Wake callback must be enqueue-only and never drop synchronously.
        {
            let _caller_guard = caller_mutex.lock().unwrap();
            waker.wake();
            // Must return without hanging on caller_mutex!
        }

        task.detach();
    }

    /// A wake may mark the task scheduled before its scheduler callback reaches
    /// the queue. Shutdown must wait for that callback, not lose the parked task.
    #[test]
    fn executor_drop_waits_for_off_thread_wake_already_in_transit() {
        let _lock = TEST_LOCK.lock().unwrap();
        let owner = std::thread::current().id();
        let limits = MainThreadAdmissionLimits::new(2, 64, 0, 0).unwrap();
        let identity = try_allocate_main_thread_scheduler_identity().unwrap();
        let queue = Arc::new(SimpleExecutorQueue::new(identity, limits));
        let (entered_tx, entered_rx) = std::sync::mpsc::sync_channel(1);
        let (resume_tx, resume_rx) = std::sync::mpsc::sync_channel(1);
        let resume_rx = Mutex::new(resume_rx);
        let high_queue = Arc::clone(&queue);
        let low_queue = Arc::clone(&queue);
        let binding = Arc::new(MainThreadSchedulerBinding::new(
            identity,
            limits,
            Box::new(move |runnable, admission| {
                if std::thread::current().id() != owner {
                    entered_tx.send(()).unwrap();
                    resume_rx
                        .lock()
                        .unwrap()
                        .recv_timeout(Duration::from_secs(5))
                        .unwrap();
                }
                high_queue.enqueue_admitted(runnable, admission, true)
            }),
            Box::new(move |runnable, admission| {
                low_queue.enqueue_admitted(runnable, admission, false)
            }),
        ));
        set_bounded_main_thread_scheduler(Arc::clone(&binding));
        let executor = SimpleExecutor {
            queue,
            binding: Arc::clone(&binding),
            owner_thread: owner,
            _owner_affinity: std::marker::PhantomData,
            #[cfg(feature = "async-asupersync")]
            io: None,
        };
        struct Parked {
            waker: Arc<Mutex<Option<std::task::Waker>>>,
            dropped_on: Arc<Mutex<Option<ThreadId>>>,
        }
        impl Future for Parked {
            type Output = ();
            fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
                *self.waker.lock().unwrap() = Some(cx.waker().clone());
                Poll::Pending
            }
        }
        impl Drop for Parked {
            fn drop(&mut self) {
                *self.dropped_on.lock().unwrap() = Some(std::thread::current().id());
            }
        }
        let waker = Arc::new(Mutex::new(None));
        let dropped_on = Arc::new(Mutex::new(None));
        let reservation = match try_reserve_main_thread(MainThreadServiceClass::Interactive, 8) {
            MainThreadReservationOutcome::Reserved(reservation) => reservation,
            other => panic!("expected reservation: {:?}", other),
        };
        let task = reservation.spawn_local(Parked {
            waker: Arc::clone(&waker),
            dropped_on: Arc::clone(&dropped_on),
        });
        assert!(executor.try_tick().unwrap());
        let waker = waker.lock().unwrap().take().unwrap();
        let waking = std::thread::spawn(move || waker.wake());
        entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let observer_binding = Arc::clone(&binding);
        let release = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let registry = observer_binding.registry.lock().unwrap();
                if registry.state == SpawnRegistryState::Draining {
                    assert_eq!(registry.tasks.len(), 1);
                    drop(registry);
                    resume_tx.send(()).unwrap();
                    break;
                }
                drop(registry);
                assert!(Instant::now() < deadline, "executor never entered draining");
                std::thread::yield_now();
            }
        });
        drop(executor);
        release.join().unwrap();
        waking.join().unwrap();
        assert_eq!(*dropped_on.lock().unwrap(), Some(owner));
        assert_eq!(binding.admission_snapshot().active_tasks, 0);
        assert_eq!(
            binding.registry.lock().unwrap().state,
            SpawnRegistryState::Closed
        );
        task.detach();
    }

    /// A late reservation cancels its unpolled task on the creating thread.
    #[test]
    fn late_spawn_after_executor_drop_cancels_unpolled_task_without_deadlock_or_leak() {
        let _lock = TEST_LOCK.lock().unwrap();
        let executor =
            SimpleExecutor::try_with_limits(MainThreadAdmissionLimits::new(1, 16, 0, 0).unwrap())
                .unwrap();
        let binding = capture_bounded_main_thread_scheduler().unwrap();
        let reservation = match try_reserve_main_thread(MainThreadServiceClass::Interactive, 8) {
            MainThreadReservationOutcome::Reserved(reservation) => reservation,
            outcome => panic!("expected reserved admission, got {:?}", outcome),
        };
        assert_eq!(binding.admission_snapshot().active_tasks, 1);

        // Drop the executor. Teardown transitions to Draining, completes, and seals Closed.
        drop(executor);

        // A late spawn using the previously admitted reservation after executor closure
        // must cancel the unpolled task cleanly on the creating thread and release the permit.
        let spawned = reservation.spawn_local(async {
            panic!("unpolled late task must never run");
        });

        assert!(spawned.initial_enqueue.snapshot_after_enqueue.retired);
        assert_eq!(spawned.initial_enqueue.snapshot_after_enqueue.depth, 0);
        assert_eq!(
            binding.admission_snapshot().active_tasks,
            0,
            "late unpolled task must release its admission permit on drop"
        );
        spawned.task.detach();
    }

    #[test]
    fn executor_shutdown_cancels_bootstrap_before_and_after_queue_retirement() {
        let _lock = TEST_LOCK.lock().unwrap();
        for enqueue_before_shutdown in [true, false] {
            let executor = SimpleExecutor::try_with_limits(
                MainThreadAdmissionLimits::new(1, 16, 0, 0).unwrap(),
            )
            .unwrap();
            let binding = capture_bounded_main_thread_scheduler().unwrap();
            let reservation = match try_reserve_main_thread(MainThreadServiceClass::Topology, 8) {
                MainThreadReservationOutcome::Reserved(reservation) => reservation,
                outcome => panic!("expected reservation, got {:?}", outcome),
            };
            if enqueue_before_shutdown {
                reservation
                    .handoff_to_main_thread_local(|_| panic!("cancelled factory must not run"))
                    .detach();
                assert_eq!(binding.registry.lock().unwrap().tasks.len(), 1);
                drop(executor);
            } else {
                drop(executor);
                let spawned = std::thread::spawn(move || {
                    reservation.handoff_to_main_thread_local(|_| {
                        panic!("late factory must not run");
                    })
                })
                .join()
                .unwrap();
                assert!(spawned.initial_enqueue.snapshot_after_enqueue.retired);
                assert_eq!(spawned.initial_enqueue.snapshot_after_enqueue.depth, 0);
                spawned.detach();
            }
            assert_eq!(binding.admission_snapshot().active_tasks, 0);
            assert!(binding.registry.lock().unwrap().tasks.is_empty());
        }
    }

    #[test]
    fn simple_executor_bounded_high_priority_burst_preserves_low_priority_progress() {
        let _lock = TEST_LOCK.lock().unwrap();
        let exec = SimpleExecutor::try_with_limits(
            MainThreadAdmissionLimits::new(SIMPLE_EXECUTOR_HIGH_PRIORITY_BURST + 2, 4_096, 0, 0)
                .unwrap(),
        )
        .unwrap();
        let order = Arc::new(StdMutex::new(Vec::new()));

        let low_order = Arc::clone(&order);
        match try_spawn_with_low_priority_admission(
            MainThreadServiceClass::Background,
            1,
            async move {
                low_order.lock().unwrap().push(99usize);
            },
        ) {
            MainThreadSpawnOutcome::Spawned(spawned) => spawned.detach(),
            outcome => panic!("expected low-priority admission, got {:?}", outcome),
        }
        for sequence in 0..=SIMPLE_EXECUTOR_HIGH_PRIORITY_BURST {
            let high_order = Arc::clone(&order);
            match try_spawn_with_admission(MainThreadServiceClass::Input, 1, async move {
                high_order.lock().unwrap().push(sequence);
            }) {
                MainThreadSpawnOutcome::Spawned(spawned) => spawned.detach(),
                outcome => panic!("expected high-priority admission, got {:?}", outcome),
            }
        }

        while exec.try_tick().unwrap() {}
        let order = order.lock().unwrap();
        assert_eq!(
            &order[..SIMPLE_EXECUTOR_HIGH_PRIORITY_BURST],
            &(0..SIMPLE_EXECUTOR_HIGH_PRIORITY_BURST).collect::<Vec<_>>()
        );
        assert_eq!(order[SIMPLE_EXECUTOR_HIGH_PRIORITY_BURST], 99);
        assert_eq!(
            order[SIMPLE_EXECUTOR_HIGH_PRIORITY_BURST + 1],
            SIMPLE_EXECUTOR_HIGH_PRIORITY_BURST
        );
        assert_eq!(exec.admission_snapshot().active_tasks, 0);
    }

    #[test]
    fn simple_executor_self_wake_requeues_without_a_second_admission() {
        let _lock = TEST_LOCK.lock().unwrap();
        let exec =
            SimpleExecutor::try_with_limits(MainThreadAdmissionLimits::new(1, 16, 0, 0).unwrap())
                .unwrap();
        let polls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let polls_in_task = Arc::clone(&polls);
        let spawned = match try_spawn_with_admission(
            MainThreadServiceClass::Input,
            8,
            std::future::poll_fn(move |cx| {
                if polls_in_task.fetch_add(1, Ordering::SeqCst) == 0 {
                    cx.waker().wake_by_ref();
                    Poll::Pending
                } else {
                    Poll::Ready(9)
                }
            }),
        ) {
            MainThreadSpawnOutcome::Spawned(spawned) => spawned,
            outcome => panic!("expected admitted self-waking task, got {:?}", outcome),
        };
        let ticket = spawned.admission_receipt().task_ticket;
        let task = spawned.into_task();

        assert!(exec.try_tick().unwrap());
        assert_eq!(exec.queue_snapshot().depth, 1);
        assert_eq!(exec.admission_snapshot().active_tasks, 1);
        assert!(exec.try_tick().unwrap());
        assert_eq!(block_on(task), 9);
        assert_eq!(exec.admission_snapshot().active_tasks, 0);
        assert_eq!(polls.load(Ordering::SeqCst), 2);
        assert!(ticket.get() > 0);
    }

    #[test]
    fn set_schedulers_marks_configured() {
        let _lock = TEST_LOCK.lock().unwrap();
        set_schedulers(Box::new(|_| {}), Box::new(|_| {}));
        assert!(is_scheduler_configured());
    }

    #[test]
    fn schedule_callback_runs_outside_scheduler_lock() {
        let _lock = TEST_LOCK.lock().unwrap();
        set_schedulers(
            Box::new(|_| {
                assert!(ON_MAIN_THREAD.try_lock().is_ok());
            }),
            Box::new(|_| {}),
        );

        let (runnable, task) = async_task::spawn(async {}, |_| {});
        schedule_runnable(runnable, true);
        drop(task);
    }

    #[test]
    fn panicking_scheduler_does_not_poison_scheduler_lock() {
        let _lock = TEST_LOCK.lock().unwrap();
        set_schedulers(Box::new(|_| panic!("scheduler panic")), Box::new(|_| {}));

        let (runnable, task) = async_task::spawn(async {}, |_| {});
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            schedule_runnable(runnable, true);
        }));
        assert!(result.is_err());
        drop(task);

        set_schedulers(Box::new(|_| {}), Box::new(|_| {}));
    }

    #[test]
    fn local_task_wakes_remain_bound_to_the_scheduler_captured_at_creation() {
        struct DropThread {
            observed: Arc<StdMutex<Option<ThreadId>>>,
        }

        impl Drop for DropThread {
            fn drop(&mut self) {
                *self.observed.lock().unwrap() = Some(std::thread::current().id());
            }
        }

        let _lock = TEST_LOCK.lock().unwrap();
        let owner = std::thread::current().id();
        let (old_tx, old_rx) = unbounded();
        let old_tx_low = old_tx.clone();
        set_schedulers(
            Box::new(move |runnable| old_tx.send(runnable).unwrap()),
            Box::new(move |runnable| old_tx_low.send(runnable).unwrap()),
        );

        let drop_thread = Arc::new(StdMutex::new(None));
        let drop_thread_in_task = Arc::clone(&drop_thread);
        let polls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let polls_in_task = Arc::clone(&polls);
        let task = spawn(async move {
            let _drop_thread = DropThread {
                observed: drop_thread_in_task,
            };
            std::future::poll_fn(move |cx| {
                if polls_in_task.fetch_add(1, Ordering::SeqCst) == 0 {
                    cx.waker().wake_by_ref();
                }
                Poll::<()>::Pending
            })
            .await;
        });

        let (replacement_tx, replacement_rx) = unbounded();
        let replacement_tx_low = replacement_tx.clone();
        std::thread::spawn(move || {
            set_schedulers(
                Box::new(move |runnable| replacement_tx.send(runnable).unwrap()),
                Box::new(move |runnable| replacement_tx_low.send(runnable).unwrap()),
            );
        })
        .join()
        .unwrap();

        old_rx
            .recv()
            .expect("the initial runnable belongs to the captured scheduler")
            .run();
        let second = old_rx
            .recv()
            .expect("a self-wake must return to the captured scheduler");
        assert!(matches!(
            replacement_rx.try_recv(),
            Err(flume::TryRecvError::Empty)
        ));

        drop(second);
        assert_eq!(*drop_thread.lock().unwrap(), Some(owner));
        assert_eq!(polls.load(Ordering::SeqCst), 1);
        drop(task);
        set_schedulers(Box::new(|_| {}), Box::new(|_| {}));
    }

    #[test]
    fn recovered_scheduler_lock_clears_poison() {
        let _lock = TEST_LOCK.lock().unwrap();

        let poisoned = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = ON_MAIN_THREAD.lock().unwrap();
            panic!("poison scheduler lock for recovery regression");
        }));
        assert!(poisoned.is_err());
        assert!(ON_MAIN_THREAD.is_poisoned());

        set_schedulers(Box::new(|_| {}), Box::new(|_| {}));
        assert!(!ON_MAIN_THREAD.is_poisoned());
    }

    #[test]
    fn spawn_into_new_thread_completes() {
        let _lock = TEST_LOCK.lock().unwrap();
        let exec = ScopedExecutor::new();
        let task = spawn_into_new_thread(|| Ok(42i32));
        let result = block_on(exec.run(task));
        assert_eq!(result.unwrap(), 42);
        drop(exec);
    }

    #[test]
    fn spawn_into_new_thread_with_error() {
        let _lock = TEST_LOCK.lock().unwrap();
        let exec = ScopedExecutor::new();
        let task = spawn_into_new_thread(|| -> anyhow::Result<i32> {
            Err(anyhow::anyhow!("thread error"))
        });
        let result = block_on(exec.run(task));
        assert!(result.is_err());
        assert_eq!(result.unwrap_err().to_string(), "thread error");
        drop(exec);
    }

    #[test]
    fn spawn_into_new_thread_with_computation() {
        let _lock = TEST_LOCK.lock().unwrap();
        let exec = ScopedExecutor::new();
        let task = spawn_into_new_thread(|| {
            let sum: i32 = (1..=10).sum();
            Ok(sum)
        });
        let result = block_on(exec.run(task));
        assert_eq!(result.unwrap(), 55);
        drop(exec);
    }

    // ── Additional block_on tests ────────────────────────────

    #[test]
    fn block_on_with_nested_async() {
        let result = block_on(async {
            let inner = async { 10 };
            inner.await + 5
        });
        assert_eq!(result, 15);
    }

    #[test]
    fn block_on_with_unit() {
        block_on(async {});
    }

    #[test]
    fn block_on_with_vec() {
        let result = block_on(async { vec![1, 2, 3] });
        assert_eq!(result, vec![1, 2, 3]);
    }

    // ── Scoped executor additional tests ─────────────────────

    #[test]
    fn scoped_executor_runs_multiple_futures() {
        let _lock = TEST_LOCK.lock().unwrap();
        let exec = ScopedExecutor::new();
        let t1 = spawn_into_main_thread(async { 1 });
        let t2 = spawn_into_main_thread(async { 2 });
        let t3 = spawn_into_main_thread(async { 3 });
        let result = block_on(exec.run(async { t1.await + t2.await + t3.await }));
        assert_eq!(result, 6);
        drop(exec);
    }

    #[test]
    fn scoped_executor_supports_bounded_main_thread_reservations() {
        let _lock = TEST_LOCK.lock().unwrap();
        let exec = ScopedExecutor::new();
        let reservation = match try_reserve_main_thread(MainThreadServiceClass::Input, 64) {
            MainThreadReservationOutcome::Reserved(reservation) => reservation,
            other => panic!("scoped bounded reservation was rejected: {:?}", other),
        };
        let admitted = reservation.spawn(async { 123_u32 });
        assert_eq!(
            admitted
                .initial_enqueue_receipt()
                .snapshot_after_enqueue
                .depth,
            1
        );
        let result = block_on(exec.run(admitted.into_task()));
        assert_eq!(result, 123);
        drop(exec);
    }

    #[test]
    fn scoped_executor_retirement_absorbs_late_admitted_wake_without_panicking() {
        let _lock = TEST_LOCK.lock().unwrap();
        let exec = ScopedExecutor::new();
        let waker_slot = Arc::new(StdMutex::new(None));
        let reservation = match try_reserve_main_thread(MainThreadServiceClass::Input, 64) {
            MainThreadReservationOutcome::Reserved(reservation) => reservation,
            other => panic!("scoped bounded reservation was rejected: {:?}", other),
        };
        reservation
            .spawn(StoredWakerFuture {
                slot: Arc::clone(&waker_slot),
            })
            .into_task()
            .detach();
        block_on(exec.run(std::future::poll_fn(|cx| {
            if waker_slot.lock().unwrap().is_some() {
                Poll::Ready(())
            } else {
                cx.waker().wake_by_ref();
                Poll::Pending
            }
        })));
        drop(exec);

        let late_waker = waker_slot
            .lock()
            .unwrap()
            .take()
            .expect("admitted future stored its exact scheduler waker");
        assert!(
            std::thread::spawn(move || late_waker.wake()).join().is_ok(),
            "a late admitted wake must be absorbed after scoped scheduler retirement"
        );
    }

    #[test]
    fn scoped_executor_chained_async() {
        let _lock = TEST_LOCK.lock().unwrap();
        let exec = ScopedExecutor::new();
        let result = block_on(exec.run(async {
            let a = async { 10 }.await;
            let b = async { 20 }.await;
            a + b
        }));
        assert_eq!(result, 30);
        drop(exec);
    }

    #[test]
    fn scoped_executor_spawn_low_priority_with_computation() {
        let _lock = TEST_LOCK.lock().unwrap();
        let exec = ScopedExecutor::new();
        let task = spawn_into_main_thread_with_low_priority(async {
            let sum: i32 = (1..=5).sum();
            sum
        });
        let result = block_on(exec.run(task));
        assert_eq!(result, 15);
        drop(exec);
    }

    // ── spawn_into_new_thread additional tests ───────────────

    #[test]
    fn spawn_into_new_thread_with_sleep() {
        let _lock = TEST_LOCK.lock().unwrap();
        let exec = ScopedExecutor::new();
        let task = spawn_into_new_thread(|| {
            std::thread::sleep(std::time::Duration::from_millis(10));
            Ok(String::from("delayed"))
        });
        let result = block_on(exec.run(task));
        assert_eq!(result.unwrap(), "delayed");
        drop(exec);
    }

    #[test]
    fn spawn_multiple_threads() {
        let _lock = TEST_LOCK.lock().unwrap();
        let exec = ScopedExecutor::new();
        let t1 = spawn_into_new_thread(|| Ok(1i32));
        let t2 = spawn_into_new_thread(|| Ok(2i32));
        let t3 = spawn_into_new_thread(|| Ok(3i32));
        let result = block_on(exec.run(async {
            let a = t1.await.unwrap();
            let b = t2.await.unwrap();
            let c = t3.await.unwrap();
            a + b + c
        }));
        assert_eq!(result, 6);
        drop(exec);
    }

    #[test]
    fn spawn_into_new_thread_returns_vec() {
        let _lock = TEST_LOCK.lock().unwrap();
        let exec = ScopedExecutor::new();
        let task = spawn_into_new_thread(|| Ok(vec![1u8, 2, 3, 4, 5]));
        let result = block_on(exec.run(task));
        assert_eq!(result.unwrap(), vec![1, 2, 3, 4, 5]);
        drop(exec);
    }

    // ── get_scoped helper ────────────────────────────────────

    #[test]
    fn get_scoped_none_without_executor() {
        let _lock = TEST_LOCK.lock().unwrap();
        assert!(
            lock_or_recover(&SCOPED_EXECUTOR).executor.is_none(),
            "serialized promise tests must not inherit an active scoped executor"
        );
        assert!(get_scoped().is_none());
    }

    #[test]
    fn get_scoped_some_with_executor() {
        let _lock = TEST_LOCK.lock().unwrap();
        let _exec = ScopedExecutor::new();
        assert!(get_scoped().is_some());
    }

    #[test]
    fn block_on_with_bool() {
        let result = block_on(async { true });
        assert!(result);
    }

    #[test]
    fn block_on_with_option_some() {
        let result = block_on(async { Some(42) });
        assert_eq!(result, Some(42));
    }

    #[test]
    fn block_on_with_option_none() {
        let result: Option<i32> = block_on(async { None });
        assert!(result.is_none());
    }

    #[test]
    fn block_on_with_result_err() {
        let result: anyhow::Result<i32> = block_on(async { Err(anyhow!("async err")) });
        assert_eq!(result.unwrap_err().to_string(), "async err");
    }

    #[test]
    fn scoped_executor_runs_string_future() {
        let _lock = TEST_LOCK.lock().unwrap();
        let exec = ScopedExecutor::new();
        let result = block_on(exec.run(async { String::from("scoped") }));
        assert_eq!(result, "scoped");
        drop(exec);
    }

    #[test]
    fn spawn_into_new_thread_with_bool_result() {
        let _lock = TEST_LOCK.lock().unwrap();
        let exec = ScopedExecutor::new();
        let task = spawn_into_new_thread(|| Ok(true));
        let result = block_on(exec.run(task));
        assert!(result.unwrap());
        drop(exec);
    }

    #[test]
    fn scoped_executor_run_with_result_err() {
        let _lock = TEST_LOCK.lock().unwrap();
        let exec = ScopedExecutor::new();
        let result: anyhow::Result<i32> = block_on(exec.run(async { Err(anyhow!("scoped err")) }));
        assert_eq!(result.unwrap_err().to_string(), "scoped err");
        drop(exec);
    }

    #[test]
    fn block_on_with_large_computation() {
        let result = block_on(async {
            let sum: u64 = (1..=1000).sum();
            sum
        });
        assert_eq!(result, 500500);
    }

    #[test]
    fn spawn_into_new_thread_with_unit_result() {
        let _lock = TEST_LOCK.lock().unwrap();
        let exec = ScopedExecutor::new();
        let task = spawn_into_new_thread(|| Ok(()));
        let result = block_on(exec.run(task));
        assert!(result.is_ok());
        drop(exec);
    }

    #[test]
    fn scoped_executor_sequential_create_drop() {
        let _lock = TEST_LOCK.lock().unwrap();
        for i in 0..3 {
            let exec = ScopedExecutor::new();
            let result = block_on(exec.run(async move { i }));
            assert_eq!(result, i);
            drop(exec);
            assert!(get_scoped().is_none());
        }
    }

    #[test]
    fn spawn_into_main_thread_with_string() {
        let _lock = TEST_LOCK.lock().unwrap();
        let exec = ScopedExecutor::new();
        let task = spawn_into_main_thread(async { String::from("main thread") });
        let result = block_on(exec.run(task));
        assert_eq!(result, "main thread");
        drop(exec);
    }

    // ── SimpleExecutor construction tests ─────────────────────

    #[test]
    fn simple_executor_new_configures_scheduler() {
        let _lock = TEST_LOCK.lock().unwrap();
        let _exec = SimpleExecutor::new();
        // The constructor should mark scheduler as configured
        assert!(is_scheduler_configured());
    }

    #[cfg(all(feature = "async-asupersync", unix))]
    #[test]
    fn simple_executor_io_reactor_wakes_parked_owner_for_real_socket() {
        use std::io::{Read, Write};
        use std::os::unix::net::UnixStream;

        struct ForwardWake {
            task: std::task::Waker,
            observed: std::sync::mpsc::Sender<()>,
        }
        impl std::task::Wake for ForwardWake {
            fn wake(self: Arc<Self>) {
                self.task.wake_by_ref();
                let _ = self.observed.send(());
            }
        }

        let _lock = TEST_LOCK.lock().unwrap();
        assert!(asupersync::Cx::current().is_none());
        let exec = SimpleExecutor::with_io_runtime().unwrap();
        let owner = std::thread::current().id();
        let (mut reader, mut writer) = UnixStream::pair().unwrap();
        reader.set_nonblocking(true).unwrap();
        let (woke, wake) = std::sync::mpsc::channel();
        let done = std::rc::Rc::new(std::cell::Cell::new(false));
        let completed = std::rc::Rc::clone(&done);
        let mut registration = None;
        let reservation = match try_reserve_main_thread(MainThreadServiceClass::Interactive, 1024) {
            MainThreadReservationOutcome::Reserved(reservation) => reservation,
            other => panic!("expected socket task admission: {:?}", other),
        };
        reservation
            .spawn_local(async move {
                std::future::poll_fn(|cx| {
                    assert_eq!(std::thread::current().id(), owner);
                    let current = asupersync::Cx::current().expect("owner task I/O context");
                    let mut byte = [0];
                    match reader.read(&mut byte) {
                        Ok(1) => {
                            assert_eq!(byte, [b'x']);
                            registration.take();
                            completed.set(true);
                            Poll::Ready(())
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            let watch = current
                                .register_io(&reader, asupersync::runtime::Interest::READABLE)
                                .unwrap();
                            assert!(watch.update_waker(std::task::Waker::from(Arc::new(
                                ForwardWake {
                                    task: cx.waker().clone(),
                                    observed: woke.clone(),
                                },
                            ))));
                            registration = Some(watch);
                            Poll::Pending
                        }
                        other => panic!("unexpected socket result: {:?}", other),
                    }
                })
                .await;
            })
            .detach();
        assert!(exec.try_tick().unwrap());
        assert!(!done.get());
        assert!(asupersync::Cx::current().is_none());
        writer.write_all(b"x").unwrap();
        // Do not tick/poll the owner until the actual reactor wakes it. This
        // cannot pass through a manual retry loop or the UDS fallback timer.
        wake.recv_timeout(Duration::from_secs(5))
            .expect("reactor must wake the parked owner without polling");
        assert!(exec.try_tick().unwrap());
        assert!(done.get());
        assert!(asupersync::Cx::current().is_none());
    }

    #[cfg(feature = "async-asupersync")]
    #[test]
    fn simple_executor_io_preserves_existing_restricted_context() {
        let _lock = TEST_LOCK.lock().unwrap();
        let exec = SimpleExecutor::with_io_runtime().unwrap();
        let existing = asupersync::Cx::detached_cancel_context();
        let expected_task = existing.task_id();
        let _context = existing.set_current_restricted();
        let done = std::rc::Rc::new(std::cell::Cell::new(false));
        let completed = std::rc::Rc::clone(&done);
        let reservation = match try_reserve_main_thread(MainThreadServiceClass::Interactive, 1024) {
            MainThreadReservationOutcome::Reserved(reservation) => reservation,
            other => panic!("expected context task admission: {:?}", other),
        };
        reservation
            .spawn_local(async move {
                let current = asupersync::Cx::current().unwrap();
                assert_eq!(current.task_id(), expected_task);
                assert!(!current.capabilities().io);
                completed.set(true);
            })
            .detach();
        assert!(exec.try_tick().unwrap());
        assert!(done.get());
        assert_eq!(asupersync::Cx::current().unwrap().task_id(), expected_task);
    }

    #[cfg(all(feature = "async-asupersync", unix))]
    #[test]
    fn simple_executor_io_retires_pending_socket_on_owner_before_runtime() {
        use std::os::unix::net::UnixStream;

        struct OnDrop(std::rc::Rc<std::cell::Cell<Option<ThreadId>>>);
        impl Drop for OnDrop {
            fn drop(&mut self) {
                self.0.set(Some(std::thread::current().id()));
            }
        }

        let _lock = TEST_LOCK.lock().unwrap();
        let exec = SimpleExecutor::with_io_runtime().unwrap();
        let owner = std::thread::current().id();
        let (reader, _writer) = UnixStream::pair().unwrap();
        reader.set_nonblocking(true).unwrap();
        let dropped = std::rc::Rc::new(std::cell::Cell::new(None));
        let retired = OnDrop(std::rc::Rc::clone(&dropped));
        let reservation = match try_reserve_main_thread(MainThreadServiceClass::Interactive, 1024) {
            MainThreadReservationOutcome::Reserved(reservation) => reservation,
            other => panic!("expected pending socket admission: {:?}", other),
        };
        reservation
            .spawn_local(async move {
                let _retired = retired;
                let current = asupersync::Cx::current().expect("owner task I/O context");
                let _registration = current
                    .register_io(&reader, asupersync::runtime::Interest::READABLE)
                    .unwrap();
                std::future::pending::<()>().await;
            })
            .detach();
        assert!(exec.try_tick().unwrap());
        assert_eq!(dropped.get(), None);
        drop(exec);
        assert_eq!(dropped.get(), Some(owner));
        assert!(asupersync::Cx::current().is_none());
    }

    // ── spawn_into_new_thread captured variables ────────────

    #[test]
    fn spawn_into_new_thread_captures_variable() {
        let _lock = TEST_LOCK.lock().unwrap();
        let exec = ScopedExecutor::new();
        let captured = String::from("captured value");
        let task = spawn_into_new_thread(move || Ok(captured));
        let result = block_on(exec.run(task));
        assert_eq!(result.unwrap(), "captured value");
        drop(exec);
    }

    #[test]
    fn spawn_into_new_thread_captures_arc() {
        let _lock = TEST_LOCK.lock().unwrap();
        let exec = ScopedExecutor::new();
        let shared = Arc::new(StdMutex::new(vec![1, 2, 3]));
        let shared_clone = Arc::clone(&shared);
        let task = spawn_into_new_thread(move || {
            let data = shared_clone.lock().unwrap().clone();
            Ok(data)
        });
        let result = block_on(exec.run(task));
        assert_eq!(result.unwrap(), vec![1, 2, 3]);
        drop(exec);
    }

    // ── block_on deeper nesting ─────────────────────────────

    #[test]
    fn block_on_deeply_nested_async() {
        let result = block_on(async {
            let a = async {
                let b = async {
                    let c = async { 10 };
                    c.await + 5
                };
                b.await * 2
            };
            a.await + 1
        });
        assert_eq!(result, 31); // ((10 + 5) * 2) + 1
    }

    #[test]
    fn block_on_with_tuple() {
        let result = block_on(async { (1, "two", 3.0f64) });
        assert_eq!(result.0, 1);
        assert_eq!(result.1, "two");
        assert!((result.2 - 3.0).abs() < f64::EPSILON);
    }

    // ── Scoped executor with result type ────────────────────

    #[test]
    fn scoped_executor_spawn_returns_result_ok() {
        let _lock = TEST_LOCK.lock().unwrap();
        let exec = ScopedExecutor::new();
        let task = spawn_into_main_thread(async { Ok::<i32, anyhow::Error>(42) });
        let result = block_on(exec.run(task));
        assert_eq!(result.unwrap(), 42);
        drop(exec);
    }

    #[test]
    fn scoped_executor_spawn_returns_result_err() {
        let _lock = TEST_LOCK.lock().unwrap();
        let exec = ScopedExecutor::new();
        let task =
            spawn_into_main_thread(async { Err::<i32, anyhow::Error>(anyhow!("spawned err")) });
        let result = block_on(exec.run(task));
        assert_eq!(result.unwrap_err().to_string(), "spawned err");
        drop(exec);
    }

    // ── spawn_into_main_thread_with_low_priority additional ──

    #[test]
    fn spawn_low_priority_returns_vec() {
        let _lock = TEST_LOCK.lock().unwrap();
        let exec = ScopedExecutor::new();
        let task = spawn_into_main_thread_with_low_priority(async { vec![10, 20, 30] });
        let result = block_on(exec.run(task));
        assert_eq!(result, vec![10, 20, 30]);
        drop(exec);
    }

    #[test]
    fn spawn_low_priority_multiple_tasks() {
        let _lock = TEST_LOCK.lock().unwrap();
        let exec = ScopedExecutor::new();
        let t1 = spawn_into_main_thread_with_low_priority(async { 10 });
        let t2 = spawn_into_main_thread_with_low_priority(async { 20 });
        let result = block_on(exec.run(async { t1.await + t2.await }));
        assert_eq!(result, 30);
        drop(exec);
    }

    // ── Mixed priority tasks ────────────────────────────────

    #[test]
    fn mixed_priority_tasks_all_complete() {
        let _lock = TEST_LOCK.lock().unwrap();
        let exec = ScopedExecutor::new();
        let high = spawn_into_main_thread(async { 100 });
        let low = spawn_into_main_thread_with_low_priority(async { 200 });
        let result = block_on(exec.run(async { high.await + low.await }));
        assert_eq!(result, 300);
        drop(exec);
    }

    // ── spawn_into_new_thread with tuple result ─────────────

    #[test]
    fn spawn_into_new_thread_with_tuple() {
        let _lock = TEST_LOCK.lock().unwrap();
        let exec = ScopedExecutor::new();
        let task = spawn_into_new_thread(|| Ok((42, "hello".to_string())));
        let result = block_on(exec.run(task));
        let (num, s) = result.unwrap();
        assert_eq!(num, 42);
        assert_eq!(s, "hello");
        drop(exec);
    }

    // ── block_on with closures producing futures ────────────

    #[test]
    fn block_on_with_async_move() {
        let value = String::from("moved");
        let result = block_on(async move { value.len() });
        assert_eq!(result, 5);
    }

    // ── Sequential scoped executor reuse ────────────────────

    #[test]
    fn scoped_executor_reuse_across_iterations() {
        let _lock = TEST_LOCK.lock().unwrap();
        for i in 0..5 {
            let exec = ScopedExecutor::new();
            let task = spawn_into_main_thread(async move { i * 10 });
            let result = block_on(exec.run(task));
            assert_eq!(result, i * 10);
            drop(exec);
        }
    }

    // ── spawn_into_new_thread heavy computation ─────────────

    #[test]
    fn spawn_into_new_thread_fibonacci() {
        let _lock = TEST_LOCK.lock().unwrap();
        let exec = ScopedExecutor::new();
        let task = spawn_into_new_thread(|| {
            fn fib(n: u64) -> u64 {
                if n <= 1 {
                    return n;
                }
                let mut a = 0u64;
                let mut b = 1u64;
                for _ in 2..=n {
                    let c = a + b;
                    a = b;
                    b = c;
                }
                b
            }
            Ok(fib(20))
        });
        let result = block_on(exec.run(task));
        assert_eq!(result.unwrap(), 6765);
        drop(exec);
    }

    // ── block_on with async chain ───────────────────────────

    #[test]
    fn block_on_async_chain() {
        let result = block_on(async {
            let step1 = async { 1 }.await;
            let step2 = async move { step1 + 2 }.await;
            let step3 = async move { step2 * 3 }.await;
            step3
        });
        assert_eq!(result, 9); // (1 + 2) * 3
    }

    // ── main-thread dispatch scope guard ────────────────────

    // These tests run on their own threads (cargo test default) so the
    // thread-local flag is isolated from any concurrent test.

    #[test]
    fn dispatch_scope_default_false() {
        assert!(!is_in_main_thread_dispatch());
    }

    #[test]
    fn dispatch_scope_sets_and_clears() {
        assert!(!is_in_main_thread_dispatch());
        {
            let _scope = enter_main_thread_dispatch_scope();
            assert!(is_in_main_thread_dispatch());
        }
        assert!(
            !is_in_main_thread_dispatch(),
            "flag must be cleared when the guard drops"
        );
    }

    #[test]
    fn dispatch_scope_save_restore_across_nesting() {
        // Save/restore semantics: inner drop must not exit the outer
        // scope's invariant. This is the bug fix added on 2026-05-24
        // after the cmd+N deadlock review.
        assert!(!is_in_main_thread_dispatch());
        {
            let _outer = enter_main_thread_dispatch_scope();
            assert!(is_in_main_thread_dispatch());
            {
                let _inner = enter_main_thread_dispatch_scope();
                assert!(is_in_main_thread_dispatch());
            }
            assert!(
                is_in_main_thread_dispatch(),
                "outer scope must survive inner guard drop"
            );
        }
        assert!(!is_in_main_thread_dispatch());
    }

    #[test]
    fn block_on_panics_when_called_inside_dispatch_scope() {
        // The thread-local flag is per-test-thread so this is safe to
        // run in parallel with other tests.
        assert!(!is_in_main_thread_dispatch());
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _scope = enter_main_thread_dispatch_scope();
            // Should panic before ever evaluating the future.
            let _ = block_on(async { 42 });
        }));
        assert!(
            result.is_err(),
            "block_on must panic when called inside a main-thread dispatch scope"
        );
        // The catch_unwind unwound past the scope's drop, which must
        // have cleared the flag.
        assert!(
            !is_in_main_thread_dispatch(),
            "flag must be cleared on unwind through the guard"
        );
    }

    #[test]
    fn block_on_works_outside_dispatch_scope() {
        // Sanity: outside the scope, block_on still works.
        assert!(!is_in_main_thread_dispatch());
        let result = block_on(async { 7 });
        assert_eq!(result, 7);
    }

    /// Counterpart to `block_on_panics_when_called_inside_dispatch_scope`:
    /// `block_on_io` must be usable from the GUI main-thread spawn queue. It
    /// spawns the future onto a runtime worker and receives its one-shot result,
    /// so the worker drives the task (and its I/O) independently of the parked
    /// caller, so it does not trip the main-thread guard. Recursive use from
    /// that sole worker is a separate rejected contract tested below. This is
    /// the property the mux client reader required after the smol-to-asupersync
    /// move. GUI pane writes use a separate nonblocking admission path.
    #[test]
    fn block_on_io_is_safe_inside_dispatch_scope() {
        assert!(!is_in_main_thread_dispatch());
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _scope = enter_main_thread_dispatch_scope();
            block_on_io(async { 21 + 21 })
        }));
        assert_eq!(
            result.expect("block_on_io must not panic inside a main-thread dispatch scope"),
            42,
        );
        assert!(!is_in_main_thread_dispatch());
    }

    #[cfg(feature = "async-asupersync")]
    #[test]
    fn block_on_io_rejects_recursive_use_on_its_sole_runtime_worker() {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            block_on_io(async { block_on_io(async { 42 }) })
        }));
        let payload = result.expect_err("recursive block_on_io must fail instead of deadlocking");
        let message = payload
            .downcast_ref::<&str>()
            .copied()
            .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
            .expect("recursive rejection uses a textual panic payload");
        assert!(message.contains("cannot recursively park its sole runtime worker"));
    }

    #[cfg(feature = "async-asupersync")]
    #[test]
    fn block_on_io_rethrows_the_original_panic_payload() {
        #[derive(Debug)]
        struct PanicIdentity(Arc<()>);

        let expected_identity = Arc::new(());
        let payload_identity = Arc::clone(&expected_identity);
        let result: std::thread::Result<()> =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                block_on_io(async move {
                    std::panic::panic_any(PanicIdentity(payload_identity));
                });
            }));
        let payload = result.expect_err("block_on_io must resume the worker's panic");
        let payload = payload
            .downcast::<PanicIdentity>()
            .expect("block_on_io must preserve the original typed panic payload");
        assert!(Arc::ptr_eq(&payload.0, &expected_identity));
    }

    #[cfg(feature = "async-asupersync")]
    #[test]
    fn block_on_io_rethrows_a_future_destructor_panic_payload() {
        #[derive(Debug)]
        struct DropPanicIdentity(Arc<()>);

        struct PanicsOnDrop(Option<DropPanicIdentity>);

        impl std::future::Future for PanicsOnDrop {
            type Output = ();

            fn poll(
                self: std::pin::Pin<&mut Self>,
                _task_cx: &mut Context<'_>,
            ) -> Poll<Self::Output> {
                Poll::Ready(())
            }
        }

        impl Drop for PanicsOnDrop {
            fn drop(&mut self) {
                std::panic::panic_any(
                    self.0
                        .take()
                        .expect("future destructor must run exactly once"),
                );
            }
        }

        let expected_identity = Arc::new(());
        let payload_identity = Arc::clone(&expected_identity);
        let result: std::thread::Result<()> =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                block_on_io(PanicsOnDrop(Some(DropPanicIdentity(payload_identity))));
            }));
        let payload = result.expect_err("block_on_io must resume the destructor panic");
        let payload = payload
            .downcast::<DropPanicIdentity>()
            .expect("block_on_io must preserve the destructor's typed panic payload");
        assert!(Arc::ptr_eq(&payload.0, &expected_identity));
    }

    #[cfg(feature = "async-asupersync")]
    #[test]
    fn block_on_io_reports_sender_disconnect_as_task_cancellation() {
        let (output_tx, output_rx) = std::sync::mpsc::sync_channel::<std::thread::Result<()>>(1);
        drop(output_tx);

        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            receive_block_on_io_outcome(&output_rx)
        }));
        let payload = result.expect_err("a disconnected completion channel must panic");
        let message = payload
            .downcast_ref::<&str>()
            .copied()
            .or_else(|| payload.downcast_ref::<String>().map(String::as_str));
        assert_eq!(
            message,
            Some("task was dropped or cancelled before completion")
        );
    }

    #[cfg(feature = "async-asupersync")]
    #[test]
    fn block_on_io_completes_parallel_parked_callers_exactly_once() {
        const CALLERS: usize = 16;
        let start = Arc::new(std::sync::Barrier::new(CALLERS + 1));
        let completions = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut callers = Vec::with_capacity(CALLERS);

        for value in 0..CALLERS {
            let start = Arc::clone(&start);
            let completions = Arc::clone(&completions);
            callers.push(std::thread::spawn(move || {
                start.wait();
                block_on_io(async move {
                    sleep(Duration::from_millis(10)).await;
                    completions.fetch_add(1, Ordering::AcqRel);
                    value
                })
            }));
        }

        start.wait();
        let mut values = callers
            .into_iter()
            .map(|caller| caller.join().expect("block_on_io caller must not panic"))
            .collect::<Vec<_>>();
        values.sort_unstable();
        assert_eq!(values, (0..CALLERS).collect::<Vec<_>>());
        assert_eq!(completions.load(Ordering::Acquire), CALLERS);
    }

    #[cfg(feature = "async-asupersync")]
    #[test]
    fn block_on_io_source_parks_without_runtime_join_polling() {
        let source = include_str!("spawn.rs");
        let start = source
            .find("pub fn block_on_io<F>(future: F)")
            .expect("locate asupersync block_on_io");
        let end = source[start..]
            .find("/// Non-asupersync fallback")
            .map(|offset| start + offset)
            .expect("locate end of asupersync block_on_io");
        let implementation = &source[start..end];

        assert!(implementation.contains("sync_channel(1)"));
        assert!(implementation.contains("receive_block_on_io_outcome(&output_rx)"));
        for forbidden in [
            "ASUPERSYNC_RUNTIME.block_on",
            "park_timeout(",
            "try_recv(",
            "thread::sleep(",
            "thread::yield_now(",
        ] {
            assert!(
                !implementation.contains(forbidden),
                "block_on_io must park on completion, not poll via {}",
                forbidden
            );
        }
    }
}
