//! Concurrency slots shared by combined mode's batch pass and monitor.
//!
//! A plain FIFO semaphore lets a burst of new uploads starve the batch pass: the monitor queues
//! its whole burst at once, while the batch stream only asks for its next slot after one of its
//! assets finishes, so it ends up behind the entire burst. [`Slots`] keeps one waiting line per
//! [`Lane`] and, when both have work, hands freed slots to them in turn. A lane with nothing
//! waiting never holds a slot back from the other, and the total stays at `--max-concurrent`.

use std::{
    collections::VecDeque,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};
use tokio::sync::oneshot;

/// Who is asking for a slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lane {
    /// Combined mode's pass over the existing library.
    Batch,
    /// New uploads and retries found by the monitor.
    Monitor,
}

impl Lane {
    const fn other(self) -> Self {
        match self {
            Self::Batch => Self::Monitor,
            Self::Monitor => Self::Batch,
        }
    }
}

#[derive(Debug)]
struct State {
    /// Free slots. Only non-zero while both waiting lines are empty.
    available: usize,
    /// Waiting line of [`Lane::Batch`].
    batch: VecDeque<oneshot::Sender<SlotPermit>>,
    /// Waiting line of [`Lane::Monitor`].
    monitor: VecDeque<oneshot::Sender<SlotPermit>>,
    /// Lane that gets the next freed slot when both are waiting.
    next: Lane,
}

impl State {
    const fn line(&mut self, lane: Lane) -> &mut VecDeque<oneshot::Sender<SlotPermit>> {
        match lane {
            Lane::Batch => &mut self.batch,
            Lane::Monitor => &mut self.monitor,
        }
    }
}

/// A fixed number of slots, handed out in turn between [`Lane`]s when both are waiting.
#[derive(Debug)]
pub struct Slots {
    state: Mutex<State>,
}

/// One held slot; dropping it frees the slot for the next waiter.
#[derive(Debug)]
#[must_use = "the slot is released as soon as the permit is dropped"]
pub struct SlotPermit {
    /// `None` once the slot has been returned without going through [`Drop`].
    slots: Option<Arc<Slots>>,
}

impl Slots {
    /// Creates `count` slots (at least one).
    #[must_use]
    pub fn new(count: usize) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(State {
                available: count.max(1),
                batch: VecDeque::new(),
                monitor: VecDeque::new(),
                next: Lane::Batch,
            }),
        })
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Waits for a slot for `lane`.
    ///
    /// Cancel-safe: dropping the returned future before it completes gives up the place in
    /// line, and a slot that was already handed to it goes to the next waiter.
    pub async fn acquire(self: &Arc<Self>, lane: Lane) -> SlotPermit {
        let receiver = {
            let mut state = self.lock();
            if let Some(left) = state.available.checked_sub(1) {
                state.available = left;
                drop(state);
                return SlotPermit {
                    slots: Some(Arc::clone(self)),
                };
            }
            let (sender, receiver) = oneshot::channel();
            state.line(lane).push_back(sender);
            receiver
        };
        match receiver.await {
            Ok(permit) => permit,
            // Every sender is either used or dropped by `release`, which only drops one after
            // returning the slot; a closed channel without a permit cannot happen. Wait again.
            Err(_) => Box::pin(self.acquire(lane)).await,
        }
    }

    /// Number of slots not held by anyone (for tests and diagnostics).
    #[must_use]
    pub fn available(&self) -> usize {
        self.lock().available
    }

    /// Hands the slot held by `permit` to the next waiter, or makes it available again.
    fn release(&self, permit: SlotPermit) {
        let mut state = self.lock();
        Self::hand_on(&mut state, permit);
        drop(state);
    }

    /// Gives `permit`'s slot to the next waiter (in turn between lanes), skipping waiters that
    /// gave up, or adds it to the free slots when nobody is waiting.
    fn hand_on(state: &mut State, mut permit: SlotPermit) {
        loop {
            let preferred = state.next;
            let lane = if state.line(preferred).is_empty() {
                preferred.other()
            } else {
                preferred
            };
            let Some(sender) = state.line(lane).pop_front() else {
                // Nobody waiting: return the slot without running `Drop` again.
                permit.slots = None;
                state.available = state.available.saturating_add(1);
                return;
            };
            match sender.send(permit) {
                Ok(()) => {
                    state.next = lane.other();
                    return;
                }
                // That waiter gave up (its future was dropped); try the next one.
                Err(returned) => permit = returned,
            }
        }
    }
}

impl Drop for SlotPermit {
    fn drop(&mut self) {
        if let Some(slots) = self.slots.take() {
            // Hand a fresh permit object on; this one is already emptied.
            slots.release(Self {
                slots: Some(Arc::clone(&slots)),
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use tokio::sync::mpsc;

    /// Records which lane got each slot, holding it until told to finish.
    async fn take_slot(
        slots: Arc<Slots>,
        lane: Lane,
        order: mpsc::UnboundedSender<Lane>,
        hold: Duration,
    ) {
        let _permit = slots.acquire(lane).await;
        let _sent: Result<(), _> = order.send(lane);
        tokio::time::sleep(hold).await;
    }

    #[tokio::test]
    async fn free_slots_are_taken_immediately_and_returned_on_drop() {
        let slots = Slots::new(2);
        let first = slots.acquire(Lane::Batch).await;
        let second = slots.acquire(Lane::Monitor).await;
        assert_eq!(slots.available(), 0);
        drop(first);
        assert_eq!(slots.available(), 1);
        drop(second);
        assert_eq!(slots.available(), 2);
    }

    #[tokio::test]
    async fn zero_slots_means_one() {
        let slots = Slots::new(0);
        let _permit = slots.acquire(Lane::Batch).await;
        assert_eq!(slots.available(), 0);
    }

    /// A burst of 100 monitor waiters queued ahead of the batch must not starve it: once the
    /// batch is waiting too, freed slots alternate between the lanes.
    #[tokio::test(start_paused = true)]
    async fn a_monitor_burst_does_not_starve_the_batch() {
        let slots = Slots::new(1);
        let (order_tx, mut order_rx) = mpsc::unbounded_channel();
        let blocker = slots.acquire(Lane::Batch).await;

        let mut tasks = Vec::new();
        for _ in 0..100_u32 {
            tasks.push(tokio::spawn(take_slot(
                Arc::clone(&slots),
                Lane::Monitor,
                order_tx.clone(),
                Duration::from_secs(1),
            )));
        }
        // The batch asks for its slots one at a time, after the burst, like the batch stream.
        let batch_slots = Arc::clone(&slots);
        let batch_order = order_tx.clone();
        let batch = tokio::spawn(async move {
            for _ in 0..10_u32 {
                take_slot(
                    Arc::clone(&batch_slots),
                    Lane::Batch,
                    batch_order.clone(),
                    Duration::from_secs(1),
                )
                .await;
            }
        });
        tokio::task::yield_now().await;
        drop(blocker);
        batch.await.expect("batch finished");

        drop(order_tx);
        let mut first_twenty = Vec::new();
        while let Some(lane) = order_rx.recv().await {
            if first_twenty.len() < 20 {
                first_twenty.push(lane);
            }
        }
        let batch_turns = first_twenty
            .iter()
            .filter(|lane| **lane == Lane::Batch)
            .count();
        assert!(
            batch_turns >= 9,
            "batch should get about every other slot, got {batch_turns} of 20: {first_twenty:?}"
        );
        for task in tasks {
            task.await.expect("monitor task finished");
        }
        assert_eq!(slots.available(), 1);
    }

    /// With nothing in the batch line, the monitor gets every slot (and vice versa).
    #[tokio::test(start_paused = true)]
    async fn an_idle_lane_does_not_hold_slots_back() {
        let slots = Slots::new(2);
        let (order_tx, mut order_rx) = mpsc::unbounded_channel();
        let mut tasks = Vec::new();
        for _ in 0..6_u32 {
            tasks.push(tokio::spawn(take_slot(
                Arc::clone(&slots),
                Lane::Monitor,
                order_tx.clone(),
                Duration::from_secs(1),
            )));
        }
        drop(order_tx);
        for task in tasks {
            task.await.expect("task finished");
        }
        let mut served = 0_u32;
        while order_rx.recv().await.is_some() {
            served += 1;
        }
        assert_eq!(served, 6);
        assert_eq!(slots.available(), 2);
    }

    /// A waiter that gives up keeps no slot: the slot goes to the next one in line.
    #[tokio::test(start_paused = true)]
    async fn a_cancelled_waiter_does_not_leak_its_slot() {
        let slots = Slots::new(1);
        let held = slots.acquire(Lane::Batch).await;

        let cancelled_slots = Arc::clone(&slots);
        let cancelled = tokio::spawn(async move {
            let _permit = cancelled_slots.acquire(Lane::Monitor).await;
        });
        tokio::task::yield_now().await;
        cancelled.abort();
        let _aborted: Result<(), _> = cancelled.await;

        let next_slots = Arc::clone(&slots);
        let next = tokio::spawn(async move {
            let _permit = next_slots.acquire(Lane::Batch).await;
        });
        tokio::task::yield_now().await;
        drop(held);
        next.await.expect("next waiter got the slot");
        assert_eq!(slots.available(), 1);
    }
}
