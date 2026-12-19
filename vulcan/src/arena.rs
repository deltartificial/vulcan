//! Bump arenas with a fixed capacity.
//!
//! Short-lived graphs (ASTs, IR, per-request scratch data) are allocated in a [`Bump`] arena: an
//! allocation is a pointer bump, there is no per-object header, and the whole arena is freed at
//! once. With one arena per thread ([`ThreadArenas`]), parallel phases allocate without
//! contention.
//!
//! Every arena of this module gets its whole budget at construction
//! ([`BumpExtension::with_fixed_capacity`]) and never grows past it: the first chunk covers the
//! budget, and the allocation limit refuses any further chunk.
//!
//! The arena never runs destructors. The [`BumpExtension`] helpers reject element types that
//! need [`Drop`] at compile time, because their owned memory (a `String`, a `Vec`) would leak:
//!
//! ```compile_fail
//! use vulcan::arena::{Bump, BumpExtension as _};
//!
//! let arena = Bump::with_fixed_capacity(1024);
//! arena.allocate_exact(vec![String::from("leaks")]);
//! ```

use crate::convert::{u32_from_usize, usize_from_u32};
pub use bumpalo::Bump;
use core::{
    mem::{self, MaybeUninit},
    slice,
    sync::atomic::{AtomicU32, Ordering},
};
use thread_local::ThreadLocal;

/// Extension methods for [`Bump`]: a constructor with a fixed capacity, and slice allocations
/// that refuse types that need [`Drop`].
pub trait BumpExtension {
    /// Creates an arena that holds `size_bytes` bytes and never allocates another chunk.
    ///
    /// # Panics
    ///
    /// Panics if `size_bytes` is zero: an arena that can hold nothing is a configuration error.
    #[must_use = "an arena that is never used wastes its allocation"]
    fn with_fixed_capacity(size_bytes: u32) -> Self;

    /// Moves the items of an exact-size iterator into the arena without an intermediate buffer.
    ///
    /// # Panics
    ///
    /// Panics if the arena has a fixed capacity and too little room is left for the items.
    #[expect(clippy::mut_from_ref, reason = "arena allocation hands out disjoint borrows")]
    fn allocate_exact<Value, Items>(&self, items: Items) -> &mut [Value]
    where
        Items: IntoIterator<Item = Value>,
        Items::IntoIter: ExactSizeIterator;

    /// Allocates a single value as a one-element slice, for APIs that take `&[Value]` when a node
    /// usually has one child.
    ///
    /// # Panics
    ///
    /// Panics if the arena has a fixed capacity and too little room is left for the value.
    #[expect(clippy::mut_from_ref, reason = "arena allocation hands out disjoint borrows")]
    fn allocate_one<Value>(&self, value: Value) -> &mut [Value];

    /// Reserves room for `capacity` values of one type and returns the pool that hands them
    /// out one by one, an [`ArenaPool`].
    ///
    /// # Panics
    ///
    /// Panics if the arena has a fixed capacity and too little room is left for the values.
    #[must_use = "a pool that is never used wastes its reservation"]
    fn allocate_pool<Value>(&self, capacity: u32) -> ArenaPool<'_, Value>;
}

impl BumpExtension for Bump {
    fn with_fixed_capacity(size_bytes: u32) -> Self {
        assert!(size_bytes > 0, "an arena needs a capacity of at least one byte");
        let capacity_bytes = usize_from_u32(size_bytes);
        let arena = Self::with_capacity(capacity_bytes);
        // The limit is what the first chunk holds, which may be more than the budget: `bumpalo`
        // ignores a limit below what is already allocated, and would then grow the arena.
        arena.set_allocation_limit(Some(arena.allocated_bytes()));
        assert!(arena.chunk_capacity() >= capacity_bytes, "the first chunk covers the budget");
        assert!(
            arena.allocation_limit() == Some(arena.allocated_bytes()),
            "no further chunk fits under the limit"
        );
        arena
    }

    #[inline]
    fn allocate_exact<Value, Items>(&self, items: Items) -> &mut [Value]
    where
        Items: IntoIterator<Item = Value>,
        Items::IntoIter: ExactSizeIterator,
    {
        const { assert!(!mem::needs_drop::<Value>(), "arena values must not need `Drop`") };
        // The arena itself refuses what does not fit, with a panic: one check of its position,
        // where asking it for its limit and its room first would read its state three times
        // per allocation.
        //
        // Nothing reads the iterator before the fill, neither its length nor its size hint,
        // and the arena's fallible variant is not used: any of the three stops the compiler
        // from proving that the iterator holds every item the fill loop takes, and the loop
        // then checks each item it writes.
        self.alloc_slice_fill_iter(items)
    }

    #[inline]
    fn allocate_one<Value>(&self, value: Value) -> &mut [Value] {
        const { assert!(!mem::needs_drop::<Value>(), "arena values must not need `Drop`") };
        // One value needs no loop over an iterator: the arena places it directly, and refuses
        // it if it does not fit.
        let allocated = self.try_alloc(value);
        assert!(allocated.is_ok(), "the arena has room for the items");
        let Ok(stored) = allocated else {
            unreachable!("checked above: the allocation succeeded");
        };
        let slice = slice::from_mut(stored);
        assert_eq!(slice.len(), 1, "one value, one element");
        assert!(slice.as_ptr().is_aligned(), "the arena aligns the value");
        slice
    }

    fn allocate_pool<Value>(&self, capacity: u32) -> ArenaPool<'_, Value> {
        const { assert!(!mem::needs_drop::<Value>(), "arena values must not need `Drop`") };
        let value_count = usize_from_u32(capacity);
        if self.allocation_limit().is_some() {
            let size_bytes = size_of::<Value>() * value_count;
            assert!(size_bytes <= self.chunk_capacity(), "the arena has room for the pool");
        }
        // Nothing is written: an uninitialized value has no bytes to set.
        let free = self.alloc_slice_fill_with(value_count, |_| MaybeUninit::uninit());
        assert_eq!(free.len(), value_count, "the pool holds the capacity asked for");
        ArenaPool { free, capacity }
    }
}

/// Room for a fixed number of values of one type, reserved in an arena and handed out one by
/// one.
///
/// An arena keeps its position in memory, where every allocation reads and writes it: the next
/// allocation waits for the previous one, about four cycles each. A pool reserves its room once
/// and keeps its own position, which lives in a register while a loop allocates: an allocation
/// is the write of the value, and nothing else. Use it when a phase allocates many nodes of one
/// type and knows a bound on their number, such as the nodes of a tree built from a known number
/// of tokens.
///
/// Values a pool never hands out stay reserved until the arena is reset.
///
/// ```
/// use vulcan::arena::{Bump, BumpExtension as _};
///
/// let arena = Bump::with_fixed_capacity(1024);
/// let mut pool = arena.allocate_pool::<[u32; 2]>(8);
/// let first = pool.allocate([1, 2]);
/// let second = pool.allocate([3, 4]);
/// first[0] += second[1];
/// assert_eq!(*first, [5, 2]);
/// assert_eq!(pool.remaining(), 6);
/// ```
///
/// Like the arena, a pool refuses types that need [`Drop`]:
///
/// ```compile_fail
/// use vulcan::arena::{Bump, BumpExtension as _};
///
/// let arena = Bump::with_fixed_capacity(1024);
/// let _pool = arena.allocate_pool::<String>(8);
/// ```
#[derive(Debug)]
pub struct ArenaPool<'arena, Value> {
    /// The room not handed out yet.
    free: &'arena mut [MaybeUninit<Value>],
    /// The number of values the pool was created for.
    capacity: u32,
}

impl<'arena, Value> ArenaPool<'arena, Value> {
    /// Moves `value` into the pool and returns the unique reference to it.
    ///
    /// # Panics
    ///
    /// Panics if the pool already handed out as many values as its capacity.
    #[inline]
    #[track_caller]
    pub fn allocate(&mut self, value: Value) -> ArenaBox<'arena, Value> {
        assert!(!self.free.is_empty(), "the arena pool is full: {} values", self.capacity);
        assert!(self.free.len() <= usize_from_u32(self.capacity), "the pool never grows");
        let (head, rest) = mem::take(&mut self.free).split_at_mut(1);
        self.free = rest;
        let slot = &mut head[0];
        slot.write(value)
    }

    /// Returns how many more values the pool can hold.
    #[inline]
    #[must_use = "reading the remaining room has no side effect"]
    pub const fn remaining(&self) -> u32 {
        u32_from_usize(self.free.len())
    }

    /// Returns how many values the pool was created for.
    #[inline]
    #[must_use = "reading the capacity has no side effect"]
    pub const fn capacity(&self) -> u32 {
        self.capacity
    }
}

/// The "box" of arena-allocated trees: a unique reference into the arena.
///
/// One word with a non-null niche, so `Option<ArenaBox<'arena, Value>>` is still one word. Creating
/// it is a pointer bump and dropping it does nothing; the arena frees every node at once. Use it
/// for child links in ASTs and IRs where a heap `Box<Value>` would cost a `malloc` and a `free` per
/// node.
pub type ArenaBox<'arena, Value> = &'arena mut Value;

/// The capacity of a [`ThreadArenas`]: how many threads may allocate, and how much each may.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ThreadArenasCapacity {
    /// The number of threads that may create an arena.
    pub thread_count_max: u32,
    /// The fixed capacity of each thread's arena, in bytes.
    pub arena_size_bytes: u32,
}

/// One [`Bump`] arena per thread, each with a fixed capacity.
///
/// Each thread allocates into its own arena, so parallel phases never contend on a lock. All
/// arenas live as long as `ThreadArenas`, and references into any of them can be shared across
/// threads once allocation is done. A thread that exits leaves its arena to the next thread
/// that starts, so `thread_count_max` bounds the threads alive at once.
///
/// ```
/// use vulcan::arena::{BumpExtension as _, ThreadArenas, ThreadArenasCapacity};
///
/// let capacity = ThreadArenasCapacity { thread_count_max: 4, arena_size_bytes: 1024 };
/// let mut arenas = ThreadArenas::with_capacity(capacity);
/// let shared = &arenas;
/// let slices: Vec<&[u32]> = std::thread::scope(|scope| {
///     let handles: Vec<_> = (0..4_u32)
///         .map(|thread| {
///             scope.spawn(move || &*shared.local().allocate_exact((0..8).map(|i| i * thread)))
///         })
///         .collect();
///     handles.into_iter().filter_map(|handle| handle.join().ok()).collect()
/// });
/// assert_eq!(slices[3], &[0, 3, 6, 9, 12, 15, 18, 21]);
/// assert!(arenas.allocated_bytes() >= 1024, "at least one arena of 1 KiB");
/// ```
#[derive(Debug)]
pub struct ThreadArenas {
    /// The arena of each thread that allocated so far.
    arenas: ThreadLocal<Bump>,
    /// The limits every arena and the set of arenas stay within.
    capacity: ThreadArenasCapacity,
    /// The number of arenas created so far, at most `capacity.thread_count_max`.
    arena_count: AtomicU32,
}

impl ThreadArenas {
    /// Creates an empty set of arenas. Each thread's arena is created and allocated on its first
    /// call of [`local`](Self::local): a program that seals its allocator makes every thread call
    /// it during initialization, from the start handler of its pool
    /// ([`WorkerPool`](crate::sync::WorkerPool)).
    ///
    /// # Panics
    ///
    /// Panics if either capacity is zero.
    #[must_use = "a set of arenas that is never used wastes its allocation"]
    pub fn with_capacity(capacity: ThreadArenasCapacity) -> Self {
        assert!(capacity.thread_count_max > 0, "thread arenas need at least one thread");
        assert!(capacity.arena_size_bytes > 0, "a thread arena needs at least one byte");
        let arenas = ThreadLocal::with_capacity(usize_from_u32(capacity.thread_count_max));
        Self { arenas, capacity, arena_count: AtomicU32::new(0) }
    }

    /// Returns the calling thread's arena, creating it on first use.
    ///
    /// # Panics
    ///
    /// Panics if more threads than `thread_count_max` ask for an arena.
    #[inline]
    #[must_use = "the arena is only useful to allocate in"]
    pub fn local(&self) -> &Bump {
        self.arenas.get_or(|| {
            // Relaxed: the counter only bounds how many arenas exist, it publishes no memory.
            let arena_count_before = self.arena_count.fetch_add(1, Ordering::Relaxed);
            assert!(
                arena_count_before < self.capacity.thread_count_max,
                "more threads than the thread arenas were sized for"
            );
            // Checked once, when the arena is created: `local` runs for every allocation.
            let arena = Bump::with_fixed_capacity(self.capacity.arena_size_bytes);
            let size_bytes = usize_from_u32(self.capacity.arena_size_bytes);
            let fixed =
                arena.allocation_limit().is_some_and(|limit_bytes| limit_bytes >= size_bytes);
            assert!(fixed, "every arena has a fixed capacity that covers its budget");
            assert!(arena.chunk_capacity() >= size_bytes, "the first chunk covers the budget");
            arena
        })
    }

    /// Returns the total bytes reserved by all arenas, including unused capacity.
    ///
    /// Takes `&mut self` because [`Bump`] is not `Sync`: reading another thread's arena is only
    /// sound once every thread is done allocating.
    ///
    /// # Panics
    ///
    /// Panics if an arena lost part of its budget or was not counted, a broken invariant.
    #[must_use = "reading the size has no side effect"]
    pub fn allocated_bytes(&mut self) -> u64 {
        let arena_size_bytes = usize_from_u32(self.capacity.arena_size_bytes);
        let mut size_bytes = 0_u64;
        let mut arena_count = 0_u32;
        for arena in &mut self.arenas {
            assert!(arena.allocated_bytes() >= arena_size_bytes, "an arena keeps its budget");
            size_bytes += u64::from(u32_from_usize(arena.allocated_bytes()));
            arena_count += 1;
        }
        assert_eq!(arena_count, *self.arena_count.get_mut(), "every created arena is counted");
        size_bytes
    }

    /// Frees every allocation while keeping each arena's fixed chunk for reuse.
    ///
    /// Requires `&mut self`, so no reference into the arenas can outlive the reset.
    ///
    /// # Panics
    ///
    /// Panics if a reset drops an arena's fixed chunk, a broken invariant.
    pub fn reset(&mut self) {
        let arena_size_bytes = usize_from_u32(self.capacity.arena_size_bytes);
        for arena in &mut self.arenas {
            let allocated_bytes_before = arena.allocated_bytes();
            arena.reset();
            assert_eq!(arena.allocated_bytes(), allocated_bytes_before, "the chunk is kept");
            assert!(arena.chunk_capacity() >= arena_size_bytes, "the whole budget is free again");
        }
    }
}

/// A position in a [`SliceStack`], returned by [`SliceStack::mark`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use = "a mark is needed to finish the slice"]
pub struct Mark(u32);

/// One buffer with a fixed capacity, shared by every level of a nested builder.
///
/// A parser that collects children into a local `Vec` (or a `SmallVec` on the stack) pays an
/// allocation or stack space at every nesting level. Instead, each level records its start
/// ([`mark`](Self::mark)), pushes its children onto the shared stack, then moves everything
/// above its mark into the arena with [`finish`](Self::finish). Nested levels finish first, so
/// the stack unwinds in order and its single allocation is reused for the whole run.
///
/// ```
/// use vulcan::arena::{Bump, BumpExtension as _, SliceStack};
///
/// let arena = Bump::with_fixed_capacity(1024);
/// let mut stack = SliceStack::with_capacity(4);
/// let outer = stack.mark();
/// stack.push(1_u32);
/// let inner = stack.mark();
/// stack.push(10);
/// stack.push(11);
/// let children = stack.finish(inner, &arena);
/// stack.push(2);
/// assert_eq!(children, &[10, 11]);
/// assert_eq!(stack.finish(outer, &arena), &[1, 2]);
/// ```
#[derive(Debug)]
pub struct SliceStack<Value> {
    /// The items of every unfinished level, outermost first.
    items: Vec<Value>,
    /// The number of items the stack may hold across all levels.
    capacity: u32,
}

impl<Value> SliceStack<Value> {
    /// Creates an empty stack and allocates room for `capacity` items across all levels.
    ///
    /// # Panics
    ///
    /// Panics if `capacity` is zero: a stack that can hold nothing is a configuration error.
    #[must_use = "a stack that is never used wastes its allocation"]
    pub fn with_capacity(capacity: u32) -> Self {
        assert!(capacity > 0, "a slice stack needs a capacity of at least one item");
        let items = Vec::with_capacity(usize_from_u32(capacity));
        assert!(items.capacity() >= usize_from_u32(capacity), "the allocation covers the capacity");
        Self { items, capacity }
    }

    /// Records the current top of the stack.
    ///
    /// # Panics
    ///
    /// Panics if the stack holds more items than its capacity, a broken invariant.
    pub const fn mark(&self) -> Mark {
        let top = u32_from_usize(self.items.len());
        assert!(top <= self.capacity, "the stack stays within its capacity");
        Mark(top)
    }

    /// Pushes an item for the current level.
    ///
    /// # Panics
    ///
    /// Panics if the stack already holds `capacity` items.
    #[inline]
    #[track_caller]
    pub fn push(&mut self, item: Value) {
        assert!(self.items.len() < usize_from_u32(self.capacity), "the slice stack is full");
        // Checked before the push, not after: the compiler then knows that the push cannot
        // grow the buffer, and drops the call that would, which keeps a caller's loop in
        // registers.
        assert!(self.items.len() < self.items.capacity(), "the stack never reallocates");
        self.items.push(item);
    }

    /// Returns the items pushed since `mark`.
    ///
    /// # Panics
    ///
    /// Panics if `mark` lies above the top of the stack: a level above it was finished first.
    #[inline]
    #[must_use = "reading the items has no side effect"]
    #[track_caller]
    pub fn since(&self, mark: Mark) -> &[Value] {
        self.assert_mark(mark);
        let items = &self.items[usize_from_u32(mark.0)..];
        assert!(items.len() <= usize_from_u32(self.capacity), "a level fits in the capacity");
        items
    }

    /// Moves the items pushed since `mark` into `arena` and pops them.
    ///
    /// # Panics
    ///
    /// Panics if `mark` lies above the top of the stack: levels must finish innermost first.
    #[inline]
    #[track_caller]
    pub fn finish<'arena>(&mut self, mark: Mark, arena: &'arena Bump) -> &'arena mut [Value] {
        self.assert_mark(mark);
        let start = usize_from_u32(mark.0);
        // The length of the level is not read before the move to compare it with the slice:
        // see `allocate_exact`, reading it costs the fill loop a check per item.
        let slice = arena.allocate_exact(self.items.drain(start..));
        assert_eq!(self.items.len(), start, "the stack is back at the mark");
        slice
    }

    /// Asserts that `mark` lies at or below the top of the stack.
    #[inline]
    #[track_caller]
    fn assert_mark(&self, mark: Mark) {
        // One comparison: a mark at or below the top lies within the capacity, since the top
        // does. Comparing it with the capacity as well cost a level more than its own work.
        assert!(
            usize_from_u32(mark.0) <= self.items.len(),
            "mark {} above the stack top {}: levels finished out of order",
            mark.0,
            self.items.len()
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::iter;
    use std::{panic, sync::Barrier, thread};

    /// Builds an arena of 1 KiB and allocates through every helper: the slices hold the moved
    /// values, and an empty iterator gives an empty slice.
    #[test]
    fn allocations_hold_their_values() {
        let arena = Bump::with_fixed_capacity(1024);
        assert_eq!(arena.allocate_exact(0_u32..4), &[0, 1, 2, 3]);
        assert_eq!(arena.allocate_exact(vec![1_u8, 2, 3]), &[1, 2, 3]);
        assert_eq!(arena.allocate_exact([4_i32, 5_i32]), &[4_i32, 5_i32]);
        assert_eq!(arena.allocate_one('x'), &['x']);
        assert!(arena.allocate_exact(iter::empty::<u32>()).is_empty(), "nothing in, nothing out");
    }

    /// Fills an arena to the last byte of its chunk: the last fitting allocation succeeds and
    /// the arena never allocates a second chunk.
    #[test]
    fn a_fixed_arena_fills_up_to_its_chunk() {
        let arena = Bump::with_fixed_capacity(64);
        let allocated_bytes = arena.allocated_bytes();
        let room_bytes = arena.chunk_capacity();
        assert!(room_bytes >= 64, "the chunk covers the requested capacity");
        let filled = arena.allocate_exact(iter::repeat_n(7_u8, room_bytes));
        assert_eq!(filled.len(), room_bytes);
        assert_eq!(arena.chunk_capacity(), 0, "the chunk is full");
        assert_eq!(arena.allocated_bytes(), allocated_bytes, "no second chunk");
    }

    /// Allocates one byte past a full arena, which must crash instead of growing the arena.
    #[test]
    #[should_panic(expected = "the arena has room for the items")]
    fn a_fixed_arena_refuses_the_byte_past_its_chunk() {
        let arena = Bump::with_fixed_capacity(64);
        let _filled = arena.allocate_exact(iter::repeat_n(7_u8, arena.chunk_capacity()));
        let _overflow = arena.allocate_one(8_u8);
    }

    /// Fills a pool of exactly the arena's size, one value at a time: every value keeps what was
    /// written while later ones are allocated, the references are disjoint, and the pool counts
    /// down to zero.
    #[test]
    fn a_pool_hands_out_every_value_of_its_capacity() {
        let arena = Bump::with_fixed_capacity(64);
        let mut pool = arena.allocate_pool::<[u32; 4]>(4);
        assert_eq!(pool.capacity(), 4);
        let mut nodes = Vec::with_capacity(4);
        for value in 0..4_u32 {
            assert_eq!(pool.remaining(), 4 - value, "one value less each time");
            nodes.push(pool.allocate([value; 4]));
        }
        assert_eq!(pool.remaining(), 0, "the pool is full");
        for (value, node) in (0..4_u32).zip(&mut nodes) {
            assert_eq!(**node, [value; 4], "the node keeps its value");
            node[0] = value + 10;
        }
        assert_eq!(*nodes[3], [13, 3, 3, 3], "a node is written through its reference");
        assert_eq!(*nodes[0], [10, 0, 0, 0], "and its neighbours are untouched");
    }

    /// Creates an empty pool and a pool of a type without size: the first holds nothing and
    /// takes no room, the second hands out its values without taking any.
    #[test]
    fn a_pool_may_be_empty_or_hold_values_without_size() {
        let arena = Bump::with_fixed_capacity(64);
        let room_bytes = arena.chunk_capacity();
        let empty = arena.allocate_pool::<u64>(0);
        assert_eq!(empty.remaining(), 0, "nothing to hand out");
        let mut units = arena.allocate_pool::<()>(2);
        let _first: &mut () = units.allocate(());
        assert_eq!(units.remaining(), 1);
        assert_eq!(arena.chunk_capacity(), room_bytes, "neither pool took room");
    }

    /// Allocates one value more than the pool's capacity, which must crash even though the
    /// arena has room left.
    #[test]
    #[should_panic(expected = "the arena pool is full: 2 values")]
    fn a_pool_refuses_the_value_past_its_capacity() {
        let arena = Bump::with_fixed_capacity(1024);
        let mut pool = arena.allocate_pool::<u8>(2);
        let _first = pool.allocate(1);
        let _second = pool.allocate(2);
        let _third = pool.allocate(3);
    }

    /// Reserves a pool one value larger than the arena, which must crash instead of growing the
    /// arena.
    #[test]
    #[should_panic(expected = "the arena has room for the pool")]
    fn a_fixed_arena_refuses_a_pool_past_its_chunk() {
        let arena = Bump::with_fixed_capacity(64);
        let value_count = u32_from_usize(arena.chunk_capacity() >> 3_u32) + 1;
        let _pool = arena.allocate_pool::<u64>(value_count);
    }

    /// Asks for an arena of zero bytes, a configuration error.
    #[test]
    #[should_panic(expected = "at least one byte")]
    fn a_fixed_arena_refuses_a_zero_capacity() {
        let _arena = Bump::with_fixed_capacity(0);
    }

    /// Nests two levels on a stack of exactly their size: inner levels finish first, a fresh
    /// mark sees nothing, and finishing at the top gives an empty slice.
    #[test]
    fn slice_stack_nests_up_to_its_capacity() {
        let arena = Bump::with_fixed_capacity(1024);
        let mut stack = SliceStack::with_capacity(2);
        let outer = stack.mark();
        stack.push('a');
        let inner = stack.mark();
        assert!(stack.since(inner).is_empty(), "a fresh mark sees nothing");
        stack.push('b');
        assert_eq!(stack.since(outer), &['a', 'b']);
        assert_eq!(stack.finish(inner, &arena), &['b']);
        assert_eq!(stack.finish(outer, &arena), &['a']);
        assert!(stack.finish(stack.mark(), &arena).is_empty(), "an empty level is empty");
    }

    /// Pushes one item more than the capacity, which must crash instead of reallocating.
    #[test]
    #[should_panic(expected = "the slice stack is full")]
    fn slice_stack_refuses_the_item_past_its_capacity() {
        let mut stack = SliceStack::with_capacity(2);
        stack.push(1_u8);
        stack.push(2_u8);
        stack.push(3_u8);
    }

    /// Finishes an outer level before an inner one, which leaves the inner mark above the top.
    #[test]
    #[should_panic(expected = "levels finished out of order")]
    fn slice_stack_panics_on_a_stale_mark() {
        let arena = Bump::with_fixed_capacity(64);
        let mut stack = SliceStack::with_capacity(4);
        let outer = stack.mark();
        stack.push(1_u8);
        let inner = stack.mark();
        let _outer_items = stack.finish(outer, &arena);
        let _inner_items = stack.finish(inner, &arena);
    }

    /// Allocates from as many live threads as the capacity allows, held together by a barrier
    /// so none can hand its arena to the next: each gets its own arena with the full budget, and
    /// a reset keeps every arena.
    #[test]
    fn thread_arenas_are_per_thread() {
        let capacity = ThreadArenasCapacity { thread_count_max: 3, arena_size_bytes: 2048 };
        let mut arenas = ThreadArenas::with_capacity(capacity);
        let barrier = Barrier::new(3);
        let allocate = || {
            let slice = arenas.local().allocate_exact(0_u32..256);
            assert_eq!(slice.len(), 256);
            let _leader = barrier.wait();
        };
        thread::scope(|threads| {
            for _ in 0..3_u8 {
                let _handle = threads.spawn(allocate);
            }
        });
        let allocated_bytes = arenas.allocated_bytes();
        assert!(allocated_bytes >= 3 * 2048, "three arenas of 2 KiB");
        arenas.reset();
        assert_eq!(arenas.allocated_bytes(), allocated_bytes, "a reset keeps the chunks");
    }

    /// Asks for an arena from one thread more than the capacity, which must crash.
    #[test]
    #[should_panic(expected = "more threads than the thread arenas were sized for")]
    fn thread_arenas_refuse_the_thread_past_their_capacity() {
        let capacity = ThreadArenasCapacity { thread_count_max: 1, arena_size_bytes: 64 };
        let arenas = ThreadArenas::with_capacity(capacity);
        let _main_arena = arenas.local();
        let joined =
            thread::scope(|threads| threads.spawn(|| arenas.local().allocated_bytes()).join());
        if let Err(payload) = joined {
            panic::resume_unwind(payload);
        }
    }
}
