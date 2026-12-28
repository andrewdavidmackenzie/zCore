use core::alloc::Layout;
use core::cmp::{max, min};
use core::marker::PhantomData;
use core::mem::size_of;
use core::ptr::NonNull;
use core::{fmt, ptr};

/// A heap that uses buddy system with configurable order.
pub(crate) struct Heap<const ORDER: usize> {
    // buddy system with max order of `ORDER - 1`
    free_list: [LinkedList; ORDER],

    // statistics
    user: usize,
    allocated: usize,
    total: usize,
}

impl<const ORDER: usize> Heap<ORDER> {
    /// Create an empty heap
    pub const fn new() -> Self {
        Heap {
            free_list: [LinkedList::new(); ORDER],
            user: 0,
            allocated: 0,
            total: 0,
        }
    }

    /// Create an empty heap
    pub const fn empty() -> Self {
        Self::new()
    }

    /// Add a range of memory `[start, end)` to the heap.
    ///
    /// # Safety
    ///
    /// The caller must ensure the memory range is valid, writable, and not currently managed by
    /// any other allocator or by this `Heap`. In particular, the provided `[start, end)` range
    /// must not overlap with any memory region that has already been added to this `Heap`. The
    /// range must remain available for the lifetime of this heap.
    pub unsafe fn add_to_heap(&mut self, mut start: usize, mut end: usize) {
        // avoid unaligned access on some platforms
        start = (start + size_of::<usize>() - 1) & (!size_of::<usize>() + 1);
        end &= !size_of::<usize>() + 1;
        assert!(start <= end);

        let mut total = 0;
        let mut current_start = start;

        while current_start + size_of::<usize>() <= end {
            let lowbit = current_start & (!current_start + 1);
            let mut size = min(lowbit, prev_power_of_two(end - current_start));

            // If the order of size is larger than the max order,
            // split it into smaller blocks.
            let mut order = size.trailing_zeros() as usize;
            if order > ORDER - 1 {
                order = ORDER - 1;
                size = 1 << order;
            }
            total += size;

            unsafe {
                self.free_list[order].push(current_start as *mut usize);
            }
            current_start += size;
        }

        self.total += total;
    }

    /// Add a range of memory `[start, start + size)` to the heap.
    ///
    /// # Safety
    ///
    /// The caller must ensure the memory range is valid, writable, and not currently managed by
    /// any other allocator. Additionally, the range `[start, start + size)` must be disjoint from
    /// every memory region previously added to this heap instance, whether via
    /// [`Heap::add_to_heap`] or [`Heap::init`]. The range must remain available for the lifetime
    /// of this heap.
    pub unsafe fn init(&mut self, start: usize, size: usize) {
        unsafe {
            self.add_to_heap(start, start + size);
        }
    }

    /// Alloc a range of memory from the heap satifying `layout` requirements
    pub fn alloc(&mut self, layout: Layout) -> Result<NonNull<u8>, &str> {
        let size = max(
            layout.size().next_power_of_two(),
            max(layout.align(), size_of::<usize>()),
        );
        let class = size.trailing_zeros() as usize;
        for i in class..self.free_list.len() {
            // Find the first non-empty size class
            if !self.free_list[i].is_empty() {
                // Split buffers
                for j in (class + 1..i + 1).rev() {
                    if let Some(block) = self.free_list[j].pop() {
                        unsafe {
                            self.free_list[j - 1]
                                .push((block as usize + (1 << (j - 1))) as *mut usize);
                            self.free_list[j - 1].push(block);
                        }
                    } else {
                        return Err("Failed to allocate memory");
                    }
                }

                let result = NonNull::new(
                    self.free_list[class]
                        .pop()
                        .expect("current block should have free space now")
                        as *mut u8,
                );
                if let Some(result) = result {
                    self.user += layout.size();
                    self.allocated += size;
                    return Ok(result);
                } else {
                    return Err("Failed to allocate memory");
                }
            }
        }
        Err("Failed to allocate memory")
    }

    /// Dealloc a range of memory from the heap.
    ///
    /// # Safety
    ///
    /// `ptr` and `layout` must exactly match a previous successful allocation from this specific
    /// `Heap` instance, and that allocation must not already have been deallocated.
    pub unsafe fn dealloc(&mut self, ptr: NonNull<u8>, layout: Layout) {
        let size = max(
            layout.size().next_power_of_two(),
            max(layout.align(), size_of::<usize>()),
        );
        let class = size.trailing_zeros() as usize;

        // Put back into free list
        unsafe {
            self.free_list[class].push(ptr.as_ptr() as *mut usize);
        }

        // Merge free buddy lists
        let mut current_ptr = ptr.as_ptr() as usize;
        let mut current_class = class;

        while current_class < self.free_list.len() - 1 {
            let buddy = current_ptr ^ (1 << current_class);
            let mut flag = false;
            // #1062: the buddy search walks an intrusive free list
            // stored IN heap memory. A stale write into a freed block
            // can turn the list into a cycle — the walk then spins
            // forever holding the heap IrqLock with IRQs off,
            // wedging every CPU needing an allocation (the frozen
            // boot family). Bound the walk; a list exceeding this
            // many nodes is corrupt by construction (the heap is
            // bounded by heap_size/min_class). On detection: dump
            // the chain via the lock-free early console and skip the
            // merge — the block stays on its class list, which is
            // safe (a leak, not a wedge).
            const MAX_LIST_SCAN: usize = 1 << 16;
            let mut scanned: usize = 0;
            let mut chain = [0usize; 16];
            let mut chain_len = 0usize;
            {
                let mut prev: *mut *mut usize = &mut self.free_list[current_class].head;
                let mut curr = self.free_list[current_class].head;
                while !curr.is_null() {
                    scanned += 1;
                    if scanned <= chain.len() {
                        chain[chain_len] = curr as usize;
                        chain_len += 1;
                    }
                    if scanned > MAX_LIST_SCAN {
                        // Cycle detected: dump and abort the merge.
                        // No-alloc fmt into a stack buffer; the early
                        // console is lock-free (IRQs are off here).
                        let mut buf = [0u8; 512];
                        let mut len = 0usize;
                        struct W<'a> {
                            buf: &'a mut [u8; 512],
                            len: &'a mut usize,
                        }
                        impl core::fmt::Write for W<'_> {
                            fn write_str(&mut self, s: &str) -> core::fmt::Result {
                                for &c in s.as_bytes() {
                                    if *self.len < self.buf.len() {
                                        self.buf[*self.len] = c;
                                        *self.len += 1;
                                    }
                                }
                                Ok(())
                            }
                        }
                        let mut ww = W {
                            buf: &mut buf,
                            len: &mut len,
                        };
                        let _ = core::fmt::write(
                            &mut ww,
                            format_args!(
                                "[heap-corrupt] dealloc walk exceeded {MAX_LIST_SCAN} nodes: \
                                 class={current_class} freed={:#x} buddy={:#x} chain:",
                                ptr.as_ptr() as usize,
                                buddy
                            ),
                        );
                        for a in chain.iter().take(chain_len) {
                            let _ = core::fmt::write(&mut ww, format_args!(" {a:#x}"));
                        }
                        let _ = core::fmt::write(&mut ww, format_args!(" ... (cycle)\n"));
                        let msg = core::str::from_utf8(&buf[..len])
                            .unwrap_or("[heap-corrupt] dump overflow\n");
                        crate::hal_fn::console::console_write_early(msg);
                        // Repair: leave the list intact (skip merge).
                        // The block stays on its class list — a leak,
                        // not a wedge; the dump carries the evidence.
                        break;
                    }
                    if curr as usize == buddy {
                        // Found: unlink curr (prev's next = curr's next).
                        unsafe {
                            *prev = *curr as *mut usize;
                        }
                        flag = true;
                        break;
                    }
                    unsafe {
                        prev = curr as *mut *mut usize;
                        curr = *curr as *mut usize;
                    }
                }
            }
            if scanned > MAX_LIST_SCAN {
                break; // corrupt list: do not attempt further merges
            }

            // Free buddy found
            if flag {
                self.free_list[current_class].pop();
                current_ptr = min(current_ptr, buddy);
                current_class += 1;
                unsafe {
                    self.free_list[current_class].push(current_ptr as *mut usize);
                }
            } else {
                break;
            }
        }

        self.user -= layout.size();
        self.allocated -= size;
    }

    /// Return the number of bytes that user requests
    pub fn stats_alloc_user(&self) -> usize {
        self.user
    }

    /// Return the number of bytes that are actually allocated
    pub fn stats_alloc_actual(&self) -> usize {
        self.allocated
    }

    /// Return the total number of bytes in the heap
    pub fn stats_total_bytes(&self) -> usize {
        self.total
    }
}

impl<const ORDER: usize> Default for Heap<ORDER> {
    fn default() -> Self {
        Self::new()
    }
}

impl<const ORDER: usize> fmt::Debug for Heap<ORDER> {
    fn fmt(&self, fmt: &mut fmt::Formatter) -> fmt::Result {
        fmt.debug_struct("Heap")
            .field("user", &self.user)
            .field("allocated", &self.allocated)
            .field("total", &self.total)
            .finish()
    }
}

pub fn prev_power_of_two(num: usize) -> usize {
    1 << (usize::BITS as usize - num.leading_zeros() as usize - 1)
}

/// An intrusive linked list
///
/// A clean room implementation of the one used in CS140e 2018 Winter
///
/// Thanks Sergio Benitez for his excellent work,
/// See [CS140e](https://cs140e.sergio.bz/) for more information
#[derive(Copy, Clone)]
pub struct LinkedList {
    head: *mut usize,
}

unsafe impl Send for LinkedList {}

impl LinkedList {
    /// Create a new LinkedList
    pub const fn new() -> LinkedList {
        LinkedList {
            head: ptr::null_mut(),
        }
    }

    /// Return `true` if the list is empty
    pub fn is_empty(&self) -> bool {
        self.head.is_null()
    }

    /// Push `item` to the front of the list
    ///
    /// # Safety
    ///
    /// `item` must be a valid, writable pointer, properly aligned for `usize` reads and writes.
    /// The caller must ensure that the pointed value can be used to store the next pointer for
    /// this intrusive linked list, and remains valid for as long as it is contained in the list.
    pub unsafe fn push(&mut self, item: *mut usize) {
        unsafe {
            *item = self.head as usize;
        }
        self.head = item;
    }

    /// Try to remove the first item in the list
    pub fn pop(&mut self) -> Option<*mut usize> {
        match self.is_empty() {
            true => None,
            false => {
                // Advance head pointer
                let item = self.head;
                self.head = unsafe { *item as *mut usize };
                Some(item)
            }
        }
    }

    /// Return an iterator over the items in the list
    pub fn iter(&self) -> Iter<'_> {
        Iter {
            curr: self.head,
            list: PhantomData,
        }
    }

    /// Return an mutable iterator over the items in the list
    pub fn iter_mut(&mut self) -> IterMut<'_> {
        IterMut {
            prev: &mut self.head as *mut *mut usize as *mut usize,
            curr: self.head,
            list: PhantomData,
        }
    }
}

impl Default for LinkedList {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for LinkedList {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.debug_list().entries(self.iter()).finish()
    }
}

/// An iterator over the linked list
pub struct Iter<'a> {
    curr: *mut usize,
    list: PhantomData<&'a LinkedList>,
}

impl<'a> Iterator for Iter<'a> {
    type Item = *mut usize;

    fn next(&mut self) -> Option<Self::Item> {
        if self.curr.is_null() {
            None
        } else {
            let item = self.curr;
            let next = unsafe { *item as *mut usize };
            self.curr = next;
            Some(item)
        }
    }
}

/// Represent a mutable node in `LinkedList`
pub struct ListNode {
    prev: *mut usize,
    curr: *mut usize,
}

impl ListNode {
    /// Remove the node from the list
    pub fn pop(self) -> *mut usize {
        // Skip the current one
        unsafe {
            *(self.prev) = *(self.curr);
        }
        self.curr
    }

    /// Returns the pointed address
    pub fn value(&self) -> *mut usize {
        self.curr
    }
}

/// A mutable iterator over the linked list
pub struct IterMut<'a> {
    list: PhantomData<&'a mut LinkedList>,
    prev: *mut usize,
    curr: *mut usize,
}

impl<'a> Iterator for IterMut<'a> {
    type Item = ListNode;

    fn next(&mut self) -> Option<Self::Item> {
        if self.curr.is_null() {
            None
        } else {
            let res = ListNode {
                prev: self.prev,
                curr: self.curr,
            };
            self.prev = self.curr;
            let next = unsafe { *self.curr as *mut usize };
            // Detect self-loop: if next points back to current, the
            // free list is corrupted. Panic with diagnostic info.
            if next == self.curr {
                panic!(
                    "buddy allocator: self-loop detected at {:p} (prev={:p})",
                    self.curr, self.prev
                );
            }
            self.curr = next;
            Some(res)
        }
    }
}

#[cfg(test)]
mod test {
    use super::Heap;
    use core::alloc::Layout;
    use core::mem::size_of;
    extern crate std;

    const PAGE: usize = 4096;

    #[test]
    fn test_empty_heap() {
        let mut heap = Heap::<32>::new();
        assert!(heap.alloc(Layout::from_size_align(1, 1).unwrap()).is_err());
    }

    #[test]
    fn test_heap_add() {
        let mut heap = Heap::<32>::new();
        assert!(heap.alloc(Layout::from_size_align(1, 1).unwrap()).is_err());

        // `add_to_heap` writes free-list links into the region, so the
        // backing array must be writable and the range derived from
        // `as_mut_ptr()` to avoid writing through `const`-derived pointers.
        let mut space: [usize; 100] = [0; 100];
        unsafe {
            heap.add_to_heap(
                space.as_mut_ptr() as usize,
                space.as_mut_ptr().add(100) as usize,
            );
        }
        let addr = heap.alloc(Layout::from_size_align(1, 1).unwrap());
        assert!(addr.is_ok());
    }

    #[test]
    fn test_heap_add_large() {
        // Max size of block is 2^7 == 128 bytes
        let mut heap = Heap::<8>::new();
        assert!(heap.alloc(Layout::from_size_align(1, 1).unwrap()).is_err());

        // 512 bytes of writable space (add_to_heap writes free-list links)
        let mut space: [u8; 512] = [0; 512];
        unsafe {
            heap.add_to_heap(
                space.as_mut_ptr() as usize,
                space.as_mut_ptr().add(512) as usize,
            );
        }
        let addr = heap.alloc(Layout::from_size_align(1, 1).unwrap());
        assert!(addr.is_ok());
    }

    #[test]
    fn test_heap_oom() {
        let mut heap = Heap::<32>::new();
        let mut space: [usize; 100] = [0; 100];
        unsafe {
            heap.add_to_heap(
                space.as_mut_ptr() as usize,
                space.as_mut_ptr().add(100) as usize,
            );
        }

        assert!(heap
            .alloc(Layout::from_size_align(100 * size_of::<usize>(), 1).unwrap())
            .is_err());
        assert!(heap.alloc(Layout::from_size_align(1, 1).unwrap()).is_ok());
    }

    #[test]
    fn test_heap_alloc_and_free() {
        let mut heap = Heap::<32>::new();
        assert!(heap.alloc(Layout::from_size_align(1, 1).unwrap()).is_err());

        let mut space: [usize; 100] = [0; 100];
        unsafe {
            heap.add_to_heap(
                space.as_mut_ptr() as usize,
                space.as_mut_ptr().add(100) as usize,
            );
        }
        for _ in 0..100 {
            let addr = heap.alloc(Layout::from_size_align(1, 1).unwrap()).unwrap();
            unsafe {
                heap.dealloc(addr, Layout::from_size_align(1, 1).unwrap());
            }
        }
    }

    #[test]
    fn test_heap_merge_final_order() {
        const NUM_ORDERS: usize = 5;

        let backing_size = 1 << NUM_ORDERS;
        let backing_layout = Layout::from_size_align(backing_size, backing_size).unwrap();

        // create a new heap with 5 orders
        let mut heap = Heap::<NUM_ORDERS>::new();

        // allocate host memory for use by heap
        let backing_allocation = unsafe { std::alloc::alloc(backing_layout) };

        let start = backing_allocation as usize;
        let middle = unsafe { backing_allocation.add(backing_size / 2) } as usize;
        let end = unsafe { backing_allocation.add(backing_size) } as usize;

        // add two contiguous ranges of memory
        unsafe { heap.add_to_heap(start, middle) };
        unsafe { heap.add_to_heap(middle, end) };

        // NUM_ORDERS - 1 is the maximum order of the heap
        let layout = Layout::from_size_align(1 << (NUM_ORDERS - 1), 1).unwrap();

        // allocation should succeed, using one of the added ranges
        let alloc = heap.alloc(layout).unwrap();

        // deallocation should not attempt to merge the two contiguous ranges as the next order does not exist
        unsafe {
            heap.dealloc(alloc, layout);
        }
    }

    #[test]
    fn test_linked_list() {
        let mut value1: usize = 0;
        let mut value2: usize = 0;
        let mut value3: usize = 0;
        let mut list = super::LinkedList::new();
        unsafe {
            list.push(&mut value1 as *mut usize);
            list.push(&mut value2 as *mut usize);
            list.push(&mut value3 as *mut usize);
        }

        // Test links
        assert_eq!(value3, &value2 as *const usize as usize);
        assert_eq!(value2, &value1 as *const usize as usize);
        assert_eq!(value1, 0);

        // Test iter
        let mut iter = list.iter();
        assert_eq!(iter.next(), Some(&mut value3 as *mut usize));
        assert_eq!(iter.next(), Some(&mut value2 as *mut usize));
        assert_eq!(iter.next(), Some(&mut value1 as *mut usize));
        assert_eq!(iter.next(), None);

        // Test iter_mut

        let mut iter_mut = list.iter_mut();
        assert_eq!(iter_mut.next().unwrap().pop(), &mut value3 as *mut usize);

        // Test pop
        assert_eq!(list.pop(), Some(&mut value2 as *mut usize));
        assert_eq!(list.pop(), Some(&mut value1 as *mut usize));
        assert_eq!(list.pop(), None);
    }

    /// Mixed-size churn approximating the kernel's allocation profile
    /// (8..1024-byte objects, 4K frames, multi-page chunks): every
    /// returned block must be disjoint from all live blocks, and every
    /// block must be freeable.
    #[test]
    fn mixed_size_churn_keeps_live_blocks_disjoint() {
        use std::collections::BTreeMap;

        struct Rng(u64);
        impl Rng {
            fn next(&mut self) -> u64 {
                self.0 ^= self.0 << 13;
                self.0 ^= self.0 >> 7;
                self.0 ^= self.0 << 17;
                self.0
            }
        }

        const ARENA: usize = 8 * 1024 * 1024;
        let space = std::vec![0u8; ARENA + PAGE];
        let base = (space.as_ptr() as usize + PAGE - 1) & !(PAGE - 1);
        let mut heap = Heap::<32>::new();
        // SAFETY: test-only; page-aligned arena.
        unsafe {
            heap.add_to_heap(base, base + ARENA);
        }

        // start -> end of every live allocation.
        let mut live: BTreeMap<usize, usize> = BTreeMap::new();
        let mut rng = Rng(0x523_1044);
        for round in 0..30_000 {
            if round % 3 != 0 && !live.is_empty() {
                let i = (rng.next() as usize) % live.len();
                let (&start, &end) = live.iter().nth(i).unwrap();
                live.remove(&start);
                let size = end - start;
                let align = if size >= PAGE { PAGE } else { 8 };
                let layout = Layout::from_size_align(size, align).unwrap();
                // SAFETY: start came from this heap with this layout.
                unsafe { heap.dealloc(core::ptr::NonNull::new(start as *mut u8).unwrap(), layout) };
            } else {
                let r = rng.next();
                let (size, align) = match r % 10 {
                    0 | 1 => (8, 8),
                    2 | 3 => (16, 8),
                    4 => (24, 8),
                    5 => (104, 8),
                    6 => (256, 8),
                    7 => (1024, 8),
                    8 => (PAGE, PAGE),
                    _ => ((1 + (r as usize % 4)) * PAGE, PAGE),
                };
                let layout = Layout::from_size_align(size, align).unwrap();
                // SAFETY: test-only; layout size is nonzero.
                let Ok(ptr) = heap.alloc(layout) else {
                    continue;
                };
                let start = ptr.as_ptr() as usize;
                let end = start + size;
                if let Some((_, &prev_end)) = live.range(..start).next_back() {
                    assert!(prev_end <= start, "allocation overlaps previous live block");
                }
                if let Some((&next_start, _)) = live.range(start..).next() {
                    assert!(end <= next_start, "allocation overlaps next live block");
                }
                live.insert(start, end);
            }
        }
        for (start, end) in live {
            let size = end - start;
            let align = if size >= PAGE { PAGE } else { 8 };
            let layout = Layout::from_size_align(size, align).unwrap();
            // SAFETY: every remaining block came from this heap.
            unsafe { heap.dealloc(core::ptr::NonNull::new(start as *mut u8).unwrap(), layout) };
        }
    }

    #[test]
    fn frees_coalesce_buddies() {
        let layout = Layout::from_size_align(PAGE, PAGE).unwrap();
        let big = Layout::from_size_align(2 * PAGE, PAGE).unwrap();
        // The arena must be 2*PAGE aligned for the two 4K blocks to be
        // buddies (an 8K region that only starts 4K-aligned splits into
        // two blocks that are NOT buddies and cannot coalesce upward).
        let space = std::vec![0u8; 4 * PAGE];
        let base = (space.as_ptr() as usize + 2 * PAGE - 1) & !(2 * PAGE - 1);

        let mut heap = Heap::<32>::new();
        // SAFETY: test-only; a page-aligned 8 KiB arena inside `space`.
        unsafe {
            heap.add_to_heap(base, base + 2 * PAGE);
        }

        for _ in 0..8 {
            // SAFETY: test-only; arena is 8 KiB.
            let a = heap.alloc(layout).expect("first 4K");
            let b = heap.alloc(layout).expect("second 4K");
            assert_eq!(
                (a.as_ptr() as usize) ^ (b.as_ptr() as usize),
                PAGE,
                "the two 4K allocations must be buddies"
            );
            // SAFETY: both blocks came from this heap.
            unsafe {
                heap.dealloc(a, layout);
                heap.dealloc(b, layout);
            }
            // Only possible if the two 4K blocks coalesced.
            let all = heap.alloc(big).expect("8K after freeing both buddies");
            assert_eq!(
                all.as_ptr() as usize,
                base,
                "coalesced block must start at the arena base"
            );
            // SAFETY: block came from this heap.
            unsafe { heap.dealloc(all, big) };
        }
    }
}
