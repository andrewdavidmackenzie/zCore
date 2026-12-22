use crate::linked_list::LinkedList;
use core::alloc::Layout;
use core::cmp::{max, min};
use core::fmt;
use core::mem::size_of;
use core::ptr::NonNull;

/// A heap that uses buddy system with configurable order.
///
/// # Usage
///
/// Create a heap and add a memory region to it:
/// ```
/// use buddy_system_allocator::*;
/// # use core::mem::size_of;
/// // The max order of the buddy system is `ORDER - 1`.
/// // For example, to create a heap with a maximum block size of 2^32 bytes,
/// // you should define the heap with `ORDER = 33`.
/// let mut heap = Heap::<33>::empty();
/// # let space: [usize; 100] = [0; 100];
/// # let begin: usize = space.as_ptr() as usize;
/// # let end: usize = begin + 100 * size_of::<usize>();
/// # let size: usize = 100 * size_of::<usize>();
/// unsafe {
///     heap.init(begin, size);
///     // or
///     heap.add_to_heap(begin, end);
/// }
/// ```
pub struct Heap<const ORDER: usize> {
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
            for block in self.free_list[current_class].iter_mut() {
                if block.value() as usize == buddy {
                    block.pop();
                    flag = true;
                    break;
                }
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

pub(crate) fn prev_power_of_two(num: usize) -> usize {
    1 << (usize::BITS as usize - num.leading_zeros() as usize - 1)
}

#[cfg(test)]
mod test {
    use super::Heap;
    use core::alloc::Layout;
    use core::mem::size_of;

    #[test]
    fn test_empty_heap() {
        let mut heap = Heap::<32>::new();
        assert!(heap.alloc(Layout::from_size_align(1, 1).unwrap()).is_err());
    }

    #[test]
    fn test_heap_add() {
        let mut heap = Heap::<32>::new();
        assert!(heap.alloc(Layout::from_size_align(1, 1).unwrap()).is_err());

        let space: [usize; 100] = [0; 100];
        unsafe {
            heap.add_to_heap(space.as_ptr() as usize, space.as_ptr().add(100) as usize);
        }
        let addr = heap.alloc(Layout::from_size_align(1, 1).unwrap());
        assert!(addr.is_ok());
    }

    #[test]
    fn test_heap_add_large() {
        // Max size of block is 2^7 == 128 bytes
        let mut heap = Heap::<8>::new();
        assert!(heap.alloc(Layout::from_size_align(1, 1).unwrap()).is_err());

        // 512 bytes of space
        let space: [u8; 512] = [0; 512];
        unsafe {
            heap.add_to_heap(space.as_ptr() as usize, space.as_ptr().add(512) as usize);
        }
        let addr = heap.alloc(Layout::from_size_align(1, 1).unwrap());
        assert!(addr.is_ok());
    }

    #[test]
    fn test_heap_oom() {
        let mut heap = Heap::<32>::new();
        let space: [usize; 100] = [0; 100];
        unsafe {
            heap.add_to_heap(space.as_ptr() as usize, space.as_ptr().add(100) as usize);
        }

        assert!(
            heap.alloc(Layout::from_size_align(100 * size_of::<usize>(), 1).unwrap())
                .is_err()
        );
        assert!(heap.alloc(Layout::from_size_align(1, 1).unwrap()).is_ok());
    }

    #[test]
    fn test_heap_alloc_and_free() {
        let mut heap = Heap::<32>::new();
        assert!(heap.alloc(Layout::from_size_align(1, 1).unwrap()).is_err());

        let space: [usize; 100] = [0; 100];
        unsafe {
            heap.add_to_heap(space.as_ptr() as usize, space.as_ptr().add(100) as usize);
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
}
