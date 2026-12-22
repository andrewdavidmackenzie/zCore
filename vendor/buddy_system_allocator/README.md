# buddy_system_allocator

[![Crates.io version][crate-img]][crate]
[![docs.rs][docs-img]][docs]

An (almost) drop-in replacement for [phil-opp/linked-list-allocator](https://github.com/phil-opp/linked-list-allocator). But it uses buddy system instead.

## Usage

The crate provides the unsynchronized [`Heap`]. To use it as a global
allocator, wrap it in a lock of your own choosing and implement
[`GlobalAlloc`] yourself:

```rust
use buddy_system_allocator::Heap;
use core::alloc::{GlobalAlloc, Layout};
use core::ptr::NonNull;
use std::sync::Mutex;

struct LockedHeap<const ORDER: usize>(Mutex<Heap<ORDER>>);

impl<const ORDER: usize> LockedHeap<ORDER> {
    const fn new() -> Self {
        LockedHeap(Mutex::new(Heap::<ORDER>::new()))
    }
}

unsafe impl<const ORDER: usize> GlobalAlloc for LockedHeap<ORDER> {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        match self.0.lock().unwrap().alloc(layout) {
            Ok(allocation) => allocation.as_ptr(),
            Err(()) => core::ptr::null_mut(),
        }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { self.0.lock().unwrap().dealloc(NonNull::new_unchecked(ptr), layout) }
    }
}

#[global_allocator]
static HEAP_ALLOCATOR: LockedHeap<32> = LockedHeap::new();
```

To initialize the allocator:

```rust
unsafe {
    HEAP_ALLOCATOR.lock().unwrap().init(heap_start, heap_size);
    // or
    HEAP_ALLOCATOR.lock().unwrap().add_to_heap(heap_start, heap_end);
}
```

You can also use `FrameAllocator`, see its documentation for usage.

## Features

- **`alloc`** (default): Provide `FrameAllocator`, which depends on a global allocator.

[`GlobalAlloc`]: https://doc.rust-lang.org/nightly/core/alloc/trait.GlobalAlloc.html

## License

Some code comes from phil-opp's linked-list-allocator.

Licensed under the MIT License. Thanks to phil-opp's linked-list-allocator for the inspiration and interface.

[crate-img]: https://img.shields.io/crates/v/buddy_system_allocator.svg
[crate]: https://crates.io/crates/buddy_system_allocator
[docs-img]: https://docs.rs/buddy_system_allocator/badge.svg
[docs]: https://docs.rs/buddy_system_allocator
