use alloc::collections::BTreeSet;
use core::alloc::Layout;
use core::cmp::{max, min};
use core::ops::Range;


fn prev_power_of_two(num: usize) -> usize {
    1 << (usize::BITS as usize - num.leading_zeros() as usize - 1)
}

/// A frame allocator that uses buddy system, requiring a global allocator.
///
/// The max order of the allocator is determined by the const generic parameter `ORDER` (`MAX_ORDER = ORDER - 1`).
/// The frame allocator will only be able to allocate ranges of size up to 2<sup>MAX_ORDER</sup>, out of a total
/// range of size at most 2<sup>MAX_ORDER + 1</sup> - 1.
///
/// # Usage
///
/// Create a frame allocator and add some frames to it:
/// ```
/// use buddy_system_allocator::*;
/// // Notice that the max order is `ORDER - 1`.
/// let mut frame = FrameAllocator::<33>::new();
/// assert!(frame.alloc(1).is_none());
///
/// frame.add_frame(0, 3);
/// let num = frame.alloc(1);
/// assert_eq!(num, Some(2));
/// let num = frame.alloc(2);
/// assert_eq!(num, Some(0));
/// ```
pub struct FrameAllocator<const ORDER: usize = 33> {
    // buddy system with max order of `ORDER - 1`
    free_list: [BTreeSet<usize>; ORDER],

    // statistics
    allocated: usize,
    total: usize,
}

impl<const ORDER: usize> FrameAllocator<ORDER> {
    /// Create an empty frame allocator
    pub const fn new() -> Self {
        Self {
            free_list: [const { BTreeSet::new() }; ORDER],
            allocated: 0,
            total: 0,
        }
    }

    /// Add a range of frame number [start, end) to the allocator
    pub fn add_frame(&mut self, start: usize, end: usize) {
        assert!(start <= end);

        let mut total = 0;
        let mut current_start = start;
        let max_block_size = 1 << (ORDER - 1);

        while current_start < end {
            let lowbit = if current_start > 0 {
                current_start & (!current_start + 1)
            } else {
                max_block_size
            };
            let size = min(
                min(lowbit, prev_power_of_two(end - current_start)),
                max_block_size,
            );
            total += size;

            self.free_list[size.trailing_zeros() as usize].insert(current_start);
            current_start += size;
        }

        self.total += total;
    }

    /// Add a range of frames to the allocator.
    pub fn insert(&mut self, range: Range<usize>) {
        self.add_frame(range.start, range.end);
    }

    /// Allocate a range of frames from the allocator, returning the first frame of the allocated
    /// range.
    pub fn alloc(&mut self, count: usize) -> Option<usize> {
        let size = count.next_power_of_two();
        self.alloc_power_of_two(size)
    }

    /// Allocate a range of frames with the given size and alignment from the allocator, returning
    /// the first frame of the allocated range.
    /// The allocated size is the maximum of the next power of two of the given size and the
    /// alignment.
    pub fn alloc_aligned(&mut self, layout: Layout) -> Option<usize> {
        let size = max(layout.size().next_power_of_two(), layout.align());
        self.alloc_power_of_two(size)
    }

    /// Try to allocate a specific range of frames `[start, start + count)` from the allocator.
    ///
    /// The `count` will be rounded up to the next power of two, same as [`alloc`]. The `start`
    /// address must be aligned to this rounded-up size (buddy system invariant).
    ///
    /// Returns `Some(start)` if the range was successfully allocated, or `None` if the range is
    /// unavailable (not managed, already allocated, or misaligned).
    pub fn alloc_at(&mut self, start: usize, count: usize) -> Option<usize> {
        let size = count.next_power_of_two();
        self.alloc_at_power_of_two(start, size)
    }

    /// Allocate a range of frames of the given size from the allocator. The size must be a power of
    /// two. The allocated range will have alignment equal to the size.
    fn alloc_power_of_two(&mut self, size: usize) -> Option<usize> {
        let class = size.trailing_zeros() as usize;
        for i in class..self.free_list.len() {
            // Find the first non-empty size class
            if !self.free_list[i].is_empty() {
                // Split buffers
                for j in (class + 1..i + 1).rev() {
                    if let Some(block_ref) = self.free_list[j].iter().next() {
                        let block = *block_ref;
                        self.free_list[j - 1].insert(block + (1 << (j - 1)));
                        self.free_list[j - 1].insert(block);
                        self.free_list[j].remove(&block);
                    } else {
                        return None;
                    }
                }

                let result = self.free_list[class].iter().next();
                if let Some(result_ref) = result {
                    let result = *result_ref;
                    self.free_list[class].remove(&result);
                    self.allocated += size;
                    return Some(result);
                } else {
                    return None;
                }
            }
        }
        None
    }

    /// Allocate a specific range of frames at the given start address with the given power-of-two
    /// size. The start address must be aligned to the size.
    fn alloc_at_power_of_two(&mut self, start: usize, size: usize) -> Option<usize> {
        let class = size.trailing_zeros() as usize;

        if start & (size - 1) != 0 {
            return None;
        }

        for i in class..self.free_list.len() {
            let block_start = start & !((1 << i) - 1);
            if self.free_list[i].remove(&block_start) {
                let mut current_start = block_start;
                for j in (class..i).rev() {
                    let mid = current_start + (1 << j);
                    if start >= mid {
                        self.free_list[j].insert(current_start);
                        current_start = mid;
                    } else {
                        self.free_list[j].insert(mid);
                    }
                }
                self.allocated += size;
                return Some(start);
            }
        }

        None
    }

    /// Deallocate a range of frames [frame, frame+count) from the frame allocator.
    ///
    /// The range should be exactly the same when it was allocated, as in heap allocator
    pub fn dealloc(&mut self, start_frame: usize, count: usize) {
        let size = count.next_power_of_two();
        self.dealloc_power_of_two(start_frame, size)
    }

    /// Deallocate a range of frames which was previously allocated by [`alloc_aligned`].
    ///
    /// The layout must be exactly the same as when it was allocated.
    pub fn dealloc_aligned(&mut self, start_frame: usize, layout: Layout) {
        let size = max(layout.size().next_power_of_two(), layout.align());
        self.dealloc_power_of_two(start_frame, size)
    }

    /// Deallocate a range of frames with the given size from the allocator. The size must be a
    /// power of two.
    fn dealloc_power_of_two(&mut self, start_frame: usize, size: usize) {
        let class = size.trailing_zeros() as usize;

        // Merge free buddy lists
        let mut current_ptr = start_frame;
        let mut current_class = class;
        while current_class < self.free_list.len() - 1 {
            let buddy = current_ptr ^ (1 << current_class);
            if self.free_list[current_class].remove(&buddy) {
                // Free buddy found
                current_ptr = min(current_ptr, buddy);
                current_class += 1;
            } else {
                break;
            }
        }

        self.free_list[current_class].insert(current_ptr);
        self.allocated -= size;
    }
}

impl<const ORDER: usize> Default for FrameAllocator<ORDER> {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod test {
    #[test]
    fn test_empty_frame_allocator() {
        let mut frame = super::FrameAllocator::<32>::new();
        assert!(frame.alloc(1).is_none());
    }

    #[test]
    fn test_frame_allocator_add() {
        let mut frame = super::FrameAllocator::<32>::new();
        assert!(frame.alloc(1).is_none());

        frame.insert(0..3);
        let num = frame.alloc(1);
        assert_eq!(num, Some(2));
        let num = frame.alloc(2);
        assert_eq!(num, Some(0));
        assert!(frame.alloc(1).is_none());
        assert!(frame.alloc(2).is_none());
    }

    #[test]
    fn test_frame_allocator_add_from_zero_keeps_large_block() {
        let mut frame = super::FrameAllocator::<7>::new();

        frame.add_frame(0, 64);

        assert_eq!(frame.alloc(64), Some(0));
    }

    #[test]
    fn test_frame_allocator_allocate_large() {
        let mut frame = super::FrameAllocator::<32>::new();
        assert_eq!(frame.alloc(10_000_000_000), None);
    }

    #[test]
    fn test_frame_allocator_add_large_size_split() {
        let mut frame = super::FrameAllocator::<32>::new();

        frame.insert(0..10_000_000_000);

        assert_eq!(frame.alloc(0x8000_0001), None);
        assert_eq!(frame.alloc(0x8000_0000), Some(0));
        assert_eq!(frame.alloc(0x8000_0000), Some(0x8000_0000));
    }

    #[test]
    fn test_frame_allocator_add_large_size() {
        let mut frame = super::FrameAllocator::<33>::new();

        frame.insert(0..10_000_000_000);
        assert_eq!(frame.alloc(0x8000_0001), Some(0));
    }

    #[test]
    fn test_frame_allocator_alloc_and_free() {
        let mut frame = super::FrameAllocator::<32>::new();
        assert!(frame.alloc(1).is_none());

        frame.add_frame(0, 1024);
        for _ in 0..100 {
            let addr = frame.alloc(512).unwrap();
            frame.dealloc(addr, 512);
        }
    }

    #[test]
    fn test_frame_allocator_alloc_and_free_complex() {
        let mut frame = super::FrameAllocator::<32>::new();
        frame.add_frame(100, 1024);
        for _ in 0..10 {
            let addr = frame.alloc(1).unwrap();
            frame.dealloc(addr, 1);
        }
        let addr1 = frame.alloc(1).unwrap();
        let addr2 = frame.alloc(1).unwrap();
        assert_ne!(addr1, addr2);
    }

    #[test]
    fn test_frame_allocator_aligned() {
        use core::alloc::Layout;

        let mut frame = super::FrameAllocator::<32>::new();
        frame.add_frame(1, 64);
        assert_eq!(
            frame.alloc_aligned(Layout::from_size_align(2, 4).unwrap()),
            Some(4)
        );
        assert_eq!(
            frame.alloc_aligned(Layout::from_size_align(2, 2).unwrap()),
            Some(2)
        );
        assert_eq!(
            frame.alloc_aligned(Layout::from_size_align(2, 1).unwrap()),
            Some(8)
        );
        assert_eq!(
            frame.alloc_aligned(Layout::from_size_align(1, 16).unwrap()),
            Some(16)
        );
    }

    #[test]
    fn test_frame_allocator_merge_final_order() {
        let mut frame = super::FrameAllocator::<2>::new();
        frame.add_frame(0, 4);

        let first = frame.alloc(2).unwrap();
        let second = frame.alloc(2).unwrap();

        frame.dealloc(first, 2);
        frame.dealloc(second, 2);

        assert_eq!(frame.alloc(2), Some(0));
    }

    #[test]
    fn test_frame_allocator_alloc_at_basic() {
        let mut frame = super::FrameAllocator::<32>::new();
        frame.add_frame(0, 4);
        assert_eq!(frame.alloc_at(0, 4), Some(0));
        assert!(frame.alloc(1).is_none());
    }

    #[test]
    fn test_frame_allocator_alloc_at_split() {
        let mut frame = super::FrameAllocator::<32>::new();
        frame.add_frame(0, 8);
        // Alloc 2 frames at address 2 (requires splitting the order-3 block)
        assert_eq!(frame.alloc_at(2, 2), Some(2));
        // Remaining: [0..2) at order 1, [4..8) at order 2
        assert_eq!(frame.alloc(2), Some(0));
        assert_eq!(frame.alloc(4), Some(4));
        assert!(frame.alloc(1).is_none());
    }

    #[test]
    fn test_frame_allocator_alloc_at_unavailable() {
        let mut frame = super::FrameAllocator::<32>::new();
        frame.add_frame(0, 8);
        assert_eq!(frame.alloc(4), Some(0));
        // [0..4) is allocated, try to alloc_at within it
        assert_eq!(frame.alloc_at(0, 2), None);
        assert_eq!(frame.alloc_at(2, 2), None);
    }

    #[test]
    fn test_frame_allocator_alloc_at_misaligned() {
        let mut frame = super::FrameAllocator::<32>::new();
        frame.add_frame(0, 16);
        // 4 frames at address 3: not aligned to 4
        assert_eq!(frame.alloc_at(3, 4), None);
        // 2 frames at address 1: not aligned to 2
        assert_eq!(frame.alloc_at(1, 2), None);
        // 1 frame at address 1: aligned to 1, should work
        assert_eq!(frame.alloc_at(1, 1), Some(1));
    }

    #[test]
    fn test_frame_allocator_alloc_at_then_dealloc() {
        let mut frame = super::FrameAllocator::<32>::new();
        frame.add_frame(0, 16);
        assert_eq!(frame.alloc_at(4, 4), Some(4));
        frame.dealloc(4, 4);
        // Buddies should merge back; full 16-frame alloc should succeed
        assert_eq!(frame.alloc(16), Some(0));
    }

    #[test]
    fn test_frame_allocator_alloc_at_outside_range() {
        let mut frame = super::FrameAllocator::<32>::new();
        frame.add_frame(0, 8);
        assert_eq!(frame.alloc_at(16, 2), None);
    }

    #[test]
    fn test_frame_allocator_alloc_at_multiple() {
        let mut frame = super::FrameAllocator::<32>::new();
        frame.add_frame(0, 16);
        assert_eq!(frame.alloc_at(0, 4), Some(0));
        assert_eq!(frame.alloc_at(4, 4), Some(4));
        assert_eq!(frame.alloc_at(8, 4), Some(8));
        assert_eq!(frame.alloc_at(12, 4), Some(12));
        assert!(frame.alloc(1).is_none());
    }

}