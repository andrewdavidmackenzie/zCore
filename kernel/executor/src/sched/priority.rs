//! Strict-priority round-robin scheduler with priority-dependent quanta
//! and dispatch pacing (#1049).
//!
//! Tasks are grouped by priority level (0-31, higher = more important).
//! `pick_next()` returns the highest-priority ready task.
//! Within the same priority level, tasks are served round-robin.
//!
//! Time slice quanta vary by priority (set in `thread.rs` via the
//! Fuchsia weight table). This controls how long a thread runs before
//! yielding to same-priority peers, but does NOT provide cross-priority
//! proportional sharing — higher-priority threads always preempt lower.
//!
//! #1049 dispatch pacing: without it, strict priority starves. A task
//! that re-arms itself faster than it parks (a polling loop — observed
//! at one wake per ~10 executor scans on the D2 boot) is ALWAYS ready
//! at its level, so `pick_next` returns it every round and every
//! lower-level task on that CPU never dispatches. Userspace threads
//! live at Zircon default priority 16 while kernel-spawned workers
//! (interrupt delivery, timer drains) run at executor DEFAULT_PRIORITY
//! (4), so one userspace poller could starve the irq-ack path
//! indefinitely — pre-#1054, a lost wake made the poller permanently
//! ready and the resulting irq starvation amplified a stall into a
//! system-wide deadlock.
//!
//! Pacing bounds the damage while preserving priority semantics: after
//! `PACING_BUDGET` consecutive picks of the SAME key, if any
//! lower-priority work is queued, the next pick serves the highest
//! non-empty lower queue once. The high-priority task still dominates
//! (it gets PACING_BUDGET of every PACING_BUDGET+1 picks).
//!
//! The dispatch bound holds for the tasks in that selected queue only:
//! with storms at several levels, the paced pick always serves the
//! highest non-empty lower queue, so deeper levels (a level-4 worker
//! under storms at 16 and 8) can still be bypassed. Full proportional
//! sharing is Fuchsia's fair scheduler (#783 Phase 3).

/// Maximum consecutive picks of the same task before one round is
/// served to waiting lower-priority work. 2 means a storming task gets
/// at most two polls per lower-priority dispatch: cheap for the common
/// case (streaks break naturally when tasks alternate or park) while
/// bounding the starvation window to a single pick.
pub const PACING_BUDGET: u32 = 2;

use crate::task_collection::{Key, MAX_PRIORITY};
use alloc::collections::VecDeque;
use hashbrown::HashMap;

/// Per-CPU scheduler state.
pub struct SchedState {
    /// Bitmask of non-empty priority levels.
    ready_bitmap: u32,
    /// Per-priority FIFO queues of ready task keys.
    queues: [VecDeque<Key>; 32],
    /// Maps task key to its priority level.
    task_priorities: HashMap<Key, usize>,
    /// The key returned by the last successful `pick_next` (#1049
    /// pacing; None after an empty pick so an idle CPU starts fresh).
    last_dispatched: Option<Key>,
    /// Consecutive picks of `last_dispatched`.
    dispatch_streak: u32,
}

/// Create a new per-CPU scheduler state.
pub fn new(_cpu_id: u8) -> SchedState {
    SchedState {
        ready_bitmap: 0,
        queues: core::array::from_fn(|_| VecDeque::new()),
        task_priorities: HashMap::new(),
        last_dispatched: None,
        dispatch_streak: 0,
    }
}

/// Called when a task is spawned at a given priority.
pub fn on_task_added(state: &mut SchedState, key: Key, priority: usize) {
    let p = priority.min(31);
    state.task_priorities.insert(key, p);
}

/// Called when a task is removed.
pub fn on_task_removed(state: &mut SchedState, key: Key) {
    if let Some(p) = state.task_priorities.remove(&key) {
        state.queues[p].retain(|&k| k != key);
        if state.queues[p].is_empty() {
            state.ready_bitmap &= !(1 << p);
        }
    }
}

/// Look up a task's CURRENT scheduling priority. The key's priority
/// bits encode the spawn priority and can be stale after
/// `change_priority`; this reads the live mapping. Returns
/// `MAX_PRIORITY` for unknown keys (treated as non-migratable).
pub fn current_priority(state: &SchedState, key: Key) -> usize {
    state
        .task_priorities
        .get(&key)
        .copied()
        .unwrap_or(MAX_PRIORITY)
}

/// Called when a task is woken (notified).
pub fn on_task_notified(state: &mut SchedState, key: Key) {
    // Only enqueue tasks that are known to the scheduler. After a task
    // is stolen (on_task_removed), stale notifications from the old
    // waker page may arrive — ignore them.
    let p = match state.task_priorities.get(&key).copied() {
        Some(p) => p,
        None => return,
    };
    // #943: set the bitmap even when the key is already queued. A
    // queue/bitmap mismatch (key queued, bit clear) makes pick_next
    // return None forever while the queued task never runs — observed
    // as the core-tests hang with RUNNABLE tasks and an empty
    // ready_bitmap. Setting the bit unconditionally heals any stale
    // clear; the queue push below keeps the bit⟹non-empty-queue
    // invariant intact.
    state.ready_bitmap |= 1 << p;
    if !state.queues[p].contains(&key) {
        state.queues[p].push_back(key);
    }
}

/// Select the highest-priority ready task.
///
/// #1049 pacing: after `PACING_BUDGET` consecutive picks of the same
/// key, if lower-priority work is queued, one pick is served from the
/// highest non-empty lower queue so a re-arming poller cannot starve
/// it. Priority order is otherwise strict.
pub fn pick_next(state: &mut SchedState) -> Option<Key> {
    if state.ready_bitmap == 0 {
        state.last_dispatched = None;
        state.dispatch_streak = 0;
        return None;
    }
    // Highest set bit = highest priority with ready tasks.
    let mut p = 31 - state.ready_bitmap.leading_zeros() as usize;
    // #1049: the storm bound. When the same task was picked
    // PACING_BUDGET times in a row and lower-priority queues hold
    // work, drop to the highest non-empty lower level for this pick.
    // The bitmap's bits below `p` are exactly the waiting lower levels.
    if state.dispatch_streak >= PACING_BUDGET {
        if let Some(&last) = state.last_dispatched.as_ref() {
            let lower_mask = state.ready_bitmap & ((1 << p) - 1);
            // Only pace when the top pick would be the SAME task again:
            // alternating high-priority tasks break the streak
            // naturally and keep full priority semantics.
            if lower_mask != 0 && state.queues[p].front() == Some(&last) {
                p = 31 - lower_mask.leading_zeros() as usize;
            }
        }
    }
    // #943: a set bit over an empty queue would shadow every lower
    // priority forever (pop returns None without clearing the bit, so
    // pick_next can never move past this level). Clear the stale bit
    // and report empty.
    let key = match state.queues[p].pop_front() {
        Some(key) => key,
        None => {
            state.ready_bitmap &= !(1 << p);
            return None;
        }
    };
    if state.queues[p].is_empty() {
        state.ready_bitmap &= !(1 << p);
    }
    // #1049: maintain the streak.
    if state.last_dispatched == Some(key) {
        // Cap at the budget: larger values change no decision, and an
        // unbounded counter would wrap in release builds (delaying
        // pacing) or overflow-panic in debug builds.
        state.dispatch_streak = (state.dispatch_streak + 1).min(PACING_BUDGET);
    } else {
        state.last_dispatched = Some(key);
        state.dispatch_streak = 1;
    }
    Some(key)
}

/// Called when the current task voluntarily yields.
pub fn on_yield(state: &mut SchedState, key: Key) {
    let p = state.task_priorities.get(&key).copied().unwrap_or(4);
    // #943: unconditional bitmap set — see on_task_notified.
    state.ready_bitmap |= 1 << p;
    if !state.queues[p].contains(&key) {
        state.queues[p].push_back(key);
    }
}

/// Called on timer tick. Returns true if the task should be preempted.
pub fn should_preempt(state: &mut SchedState, current_key: Key) -> bool {
    let current_p = state
        .task_priorities
        .get(&current_key)
        .copied()
        .unwrap_or(4);
    // Preempt if a higher-priority task is ready.
    let higher_mask = state.ready_bitmap & !((1 << (current_p + 1)) - 1);
    if higher_mask != 0 {
        return true;
    }
    // Always preempt on timer for round-robin within the same priority.
    true
}

/// Change a task's priority. Moves it between queues if it's currently
/// in a ready queue. Returns the old priority (or None if unknown).
pub fn change_priority(state: &mut SchedState, key: Key, new_priority: usize) -> Option<usize> {
    let new_p = new_priority.min(31);
    let old_p = state.task_priorities.insert(key, new_p)?;
    if old_p == new_p {
        return Some(old_p);
    }
    // If the task is in the old priority queue, move it to the new one.
    if let Some(pos) = state.queues[old_p].iter().position(|&k| k == key) {
        state.queues[old_p].remove(pos);
        if state.queues[old_p].is_empty() {
            state.ready_bitmap &= !(1 << old_p);
        }
        state.queues[new_p].push_back(key);
        state.ready_bitmap |= 1 << new_p;
    }
    Some(old_p)
}

/// Select the lowest-priority ready task (for work stealing).
/// Stealing the lowest-priority task minimizes disruption to the
/// source CPU — high-priority system tasks stay where they are.
pub fn pick_lowest(state: &mut SchedState) -> Option<Key> {
    if state.ready_bitmap == 0 {
        return None;
    }
    // Lowest set bit = lowest priority with ready tasks.
    let p = state.ready_bitmap.trailing_zeros() as usize;
    // #943: clear a stale bit over an empty queue — see pick_next.
    let key = match state.queues[p].pop_front() {
        Some(key) => key,
        None => {
            state.ready_bitmap &= !(1 << p);
            return None;
        }
    };
    if state.queues[p].is_empty() {
        state.ready_bitmap &= !(1 << p);
    }
    Some(key)
}

/// Stub: set a task as deadline (no-op in priority scheduler — deadline
/// tasks are just priority 31).
pub fn set_deadline(_state: &mut SchedState, _key: Key, _relative_deadline_ns: u64) {}

/// Stub: set a task as fair (no-op in priority scheduler).
pub fn set_fair(_state: &mut SchedState, _key: Key) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pick_next_clears_stale_bit_over_empty_queue() {
        // #943: a set ready_bitmap bit over an empty queue made
        // pick_next return None forever (the pop failed without
        // clearing the bit), shadowing every lower priority.
        let mut s = new(0);
        on_task_added(&mut s, 1, 4);
        s.ready_bitmap |= 1 << 4; // simulate the desync: bit set, queue empty
        assert_eq!(pick_next(&mut s), None);
        assert_eq!(s.ready_bitmap, 0, "stale bit must be cleared");
        // And the scheduler must keep working afterwards.
        on_task_notified(&mut s, 1);
        assert_eq!(pick_next(&mut s), Some(1));
    }

    #[test]
    fn pick_lowest_clears_stale_bit_over_empty_queue() {
        let mut s = new(0);
        on_task_added(&mut s, 5, 2);
        s.ready_bitmap |= 1 << 2; // bit set, queue empty
        assert_eq!(pick_lowest(&mut s), None);
        assert_eq!(s.ready_bitmap, 0, "stale bit must be cleared");
    }

    #[test]
    fn on_task_notified_heals_lost_bitmap_bit() {
        // #943: a task queued while its bitmap bit was lost stays
        // runnable-but-never-picked; a later notify must restore the
        // bit even though the key is already queued.
        let mut s = new(0);
        on_task_added(&mut s, 7, 4);
        s.queues[4].push_back(7); // simulate: queued...
                                  // ...but ready_bitmap bit for p=4 was never set (lost).
        assert_eq!(s.ready_bitmap, 0);
        on_task_notified(&mut s, 7);
        assert_ne!(s.ready_bitmap & (1 << 4), 0, "bit must be healed");
        assert_eq!(pick_next(&mut s), Some(7));
        assert_eq!(pick_next(&mut s), None);
    }

    #[test]
    fn spawn_path_eagerly_enqueues_born_task() {
        // #1103/#1142 spawn-loss hardening: priority_add_task's
        // on_task_added + on_task_notified sequence must leave a
        // freshly spawned task QUEUED and dispatchable immediately —
        // no scan_notifications required to "discover" its
        // born-RUNNABLE waker-page bit (that bit is the task's only
        // other ticket to a first poll and can be lost to slot
        // recycling races or a halted CPU).
        let mut s = new(0);
        on_task_added(&mut s, 42, 5);
        on_task_notified(&mut s, 42); // the priority_add_task sequence
        assert_ne!(s.ready_bitmap & (1 << 5), 0, "bit must be set");
        assert_eq!(pick_next(&mut s), Some(42), "born task must be pickable");
        assert_eq!(pick_next(&mut s), None);
        // Idempotence: a later notify (the scan consuming the born
        // waker-page bit) must not double-queue the key.
        on_task_notified(&mut s, 42);
        assert_eq!(s.queues[5].len(), 1, "no duplicate queue entry");
    }

    /// #1049: a re-arming stormer at a high priority must give waiting
    /// lower-priority work one dispatch round every PACING_BUDGET picks.
    /// The stormer is re-queued after every pick (a polling task that
    /// parks and re-arms at loop speed).
    #[test]
    fn pacing_bounds_streak_of_requeued_task() {
        let mut s = new(0);
        on_task_added(&mut s, 0x100, 16);
        on_task_added(&mut s, 0x200, 4);
        on_task_notified(&mut s, 0x100);
        on_task_notified(&mut s, 0x200);

        let mut stormer_picks = 0;
        let mut low_picks = 0;
        for i in 0..12 {
            let key = pick_next(&mut s).expect("task must be ready");
            if key == 0x100 {
                stormer_picks += 1;
                // The stormer immediately re-queues itself.
                on_task_notified(&mut s, 0x100);
            } else {
                assert_eq!(key, 0x200, "pick {} must be the stormer or the low task", i);
                low_picks += 1;
                // The lower task also re-arms (it is busy too).
                on_task_notified(&mut s, 0x200);
            }
        }
        // 12 picks with budget 2: 8 stormer, 4 lower.
        assert_eq!(stormer_picks, 8);
        assert_eq!(low_picks, 4);
    }

    /// #1049: with no lower-priority work queued, strict priority
    /// semantics are untouched — the high-priority task monopolizes.
    #[test]
    fn pacing_inert_without_lower_work() {
        let mut s = new(0);
        on_task_added(&mut s, 0x100, 16);
        on_task_notified(&mut s, 0x100);
        for _ in 0..10 {
            assert_eq!(pick_next(&mut s), Some(0x100));
            on_task_notified(&mut s, 0x100);
        }
    }

    /// #1049: alternating high-priority tasks break the streak
    /// naturally — pacing never fires and strict order is kept.
    #[test]
    fn pacing_inert_when_high_tasks_alternate() {
        let mut s = new(0);
        on_task_added(&mut s, 0xa, 16);
        on_task_added(&mut s, 0xb, 16);
        on_task_added(&mut s, 0xc, 4);
        on_task_notified(&mut s, 0xa);
        on_task_notified(&mut s, 0xb);
        on_task_notified(&mut s, 0xc);
        for _ in 0..6 {
            let key = pick_next(&mut s).unwrap();
            assert!(
                key == 0xa || key == 0xb,
                "high-priority tasks only, got {key:#x}"
            );
            on_task_notified(&mut s, key);
        }
        // The level-4 task was never picked: alternating high tasks are
        // outside pacing's scope (strict priority by design; the fair
        // scheduler is #783 Phase 3).
        assert!(!s.queues[4].is_empty());
    }

    /// #1049: pacing resets when the CPU goes idle (empty pick), so a
    /// fresh busy period starts with a clean streak.
    #[test]
    fn pacing_streak_resets_on_idle() {
        let mut s = new(0);
        on_task_added(&mut s, 0x100, 16);
        on_task_notified(&mut s, 0x100);
        assert_eq!(pick_next(&mut s), Some(0x100));
        assert_eq!(pick_next(&mut s), None);
        // Queue work again: the streak must have been cleared.
        on_task_notified(&mut s, 0x100);
        assert_eq!(pick_next(&mut s), Some(0x100));
    }

    #[test]
    fn on_task_notified_is_idempotent() {
        let mut s = new(0);
        on_task_added(&mut s, 3, 4);
        on_task_notified(&mut s, 3);
        on_task_notified(&mut s, 3);
        assert_eq!(pick_next(&mut s), Some(3));
        assert_eq!(pick_next(&mut s), None);
    }

    #[test]
    fn on_yield_heals_lost_bitmap_bit() {
        let mut s = new(0);
        on_task_added(&mut s, 9, 6);
        s.queues[6].push_back(9); // queued but bit lost
        on_yield(&mut s, 9);
        assert_ne!(s.ready_bitmap & (1 << 6), 0);
        assert_eq!(pick_next(&mut s), Some(9));
    }
}

/// #862/#829 diagnostics: human-readable scheduler state for the
/// stuck-task dumper.
pub fn debug_summary(state: &SchedState) -> alloc::string::String {
    use alloc::format;
    let mut s = format!("ready_bitmap={:#x}", state.ready_bitmap);
    for p in 0..32 {
        if !state.queues[p].is_empty() {
            s += &format!(" q[{}]={:?}", p, state.queues[p]);
        }
    }
    let mut keys: alloc::vec::Vec<Key> = state.task_priorities.keys().copied().collect();
    keys.sort_unstable();
    s += &format!(" known_keys={:?}", keys);
    s
}

/// #1103/#1146: every key currently sitting in a ready queue. The
/// [stuck] dump snapshots this once (under the sched_state lock) and
/// reports per-task membership — a stranded RUNNABLE task that is
/// queued-but-never-picked indicts the scheduler; one that is
/// neither queued nor notified indicts the wake path.
pub fn debug_queued_keys(state: &SchedState) -> alloc::vec::Vec<Key> {
    let mut keys = alloc::vec::Vec::new();
    for p in 0..32 {
        for k in state.queues[p].iter() {
            keys.push(*k);
        }
    }
    keys
}
