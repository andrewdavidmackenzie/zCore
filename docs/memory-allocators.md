# Memory allocators in zCore

> `vendor/buddy_system_allocator` only. `customizable-buddy` was removed (see history).

zCore runs two kinds of allocators, and the distinction is not "vendor vs in-tree" — it is **what they allocate**. Every bare-metal arch uses the same pair today, after a deliberate unification; the historical divergence explains why two vendors still exist on disk.

## What `vendor/` actually holds

| Directory | Crate | Role | Used? |
|---|---|---|---|
| `vendor/buddy_system_allocator` | [`buddy_system_allocator`] (vendored via `[patch.crates-io]`, `zCore/hal-impl/Cargo.toml:70`) | **kernel heap** — the `#[global_allocator]` for all bare-metal boards (x86\_64, aarch64, riscv64) | yes, every bare-metal product |
| `vendor/trapframe` | [`trapframe`] | aarch64/x86\_64/riscv trap-frame save/restore — not an allocator, kept for the D2 story | yes |
| _(no longer present)_ | `customizable-buddy` | former aarch64/riscv64 *unified* heap+frame allocator | removed `3f2c3f54`, fully dropped `a72c20f6` |

`bitmap_allocator` itself (`BitAlloc`, `BitAlloc4K`, etc.) is *not* vendored — it is a `crates.io` dependency used as the frame side of the pair.

## The pair every bare-metal arch uses today

`zCore/hal-impl/src/bare/memory.rs` (module doc lines 1–15) — one comment covers all three arches:

```text
Every bare-metal architecture uses the same pair: a bitmap
physical-frame allocator plus a buddy_system_allocator kernel heap.
The heap and frame pools are separate; the heap is a static arena
(128 MiB on x86_64 for Scudo metadata, 64 MiB on aarch64/riscv64).
```

Concretely:

- **Heap** — `buddy_system_allocator::Heap` (`zCore/hal-impl/src/bare/memory.rs:24`, `vendor/buddy_system_allocator/src/lib.rs`). `LockedHeap` is the `#[global_allocator]`; it satisfies every `alloc::` call (``Box``, ``Vec``, ``String``, etc.) from the kernel and drivers. Each size class is an intrusive free list inside already-allocated memory, so the allocator itself allocates nothing.

- **Frames** — `bitmap_allocator::{BitAlloc, BitAlloc4K/16M/…}` (`zCore/hal-impl/src/bare/memory.rs:23,31,98,120`). A flat bitset: one bit per 4 KiB page. `zCore/hal-impl/src/libos/mem.rs:12` uses the same `BitAlloc` for libos mode, and `zCore/drivers/src/utils/id_allocator.rs:4` reuses its sized variants for MSI vectors etc. The frame allocator hands out *pages* (4 KiB or 2 MiB/1 GiB huge pages), never bytes.

- **Static arenas** — `zCore/hal-impl/src/libos/mem.rs:6` (1 M pages for libos), `zCore/hal-impl/src/common/mem.rs:161` (`BitAlloc4K` for the common/physical map), and the `memory_priority` guard all reuse the bitmap crate. Even the per-page bookkeeping (`zCore/zircon-object/src/vm/page_state.rs:6` uses `BitAlloc4K` for page-state tracking) leans on it.

### How the pair cooperates

Heap allocations do not consume frames, and frame allocations do not consume heap — the pools are disjoint static arenas. That separation is the point: a frame allocation (e.g. "give me 512 contiguous pages for an ELF segment") can succeed even when the heap is fragmented into small blocks, and a burst of `Box::new` never steals pages from the VM system. Both are protected by `lock::IrqLock` (`zCore/hal-impl/src/bare/memory.rs:30`).

## History: why two allocator *styles* existed

For a while aarch64/riscv64 used a *single* pool built from `customizable-buddy` — one buddy system served both the heap (`GlobalAlloc`) and frames (`frame_alloc`/`frame_dealloc`) out of the same arena, via `zCore/hal-impl/src/bare/memory.rs`'s `customizable_buddy::BuddyAllocator` path (removed). The consequences drove the decision to drop it:

- **Per-order lists with a long tail.** Each order's free list was a single head, address-ordered, with no tail; `Node::insert` walks the list. On the aarch64 D2 boot the 8-byte order grew to **14,435 strictly increasing nodes** — not a cycle, just fragmentation, because the pool also carried frame traffic. Every allocation/free of a small object walked that list with interrupts disabled.

- **Non-overlapped frame operations.** The unified pool could split but not always coalesce correctly when frame and heap traffic interleaved; `e977bba6` added an explicit coalescing check (`frees_coalesce_buddies`) to pin it.

- **Double-free semantics.** Under #1039/#1044 the unified pool gained duplicate-insert detection, but the correct fix for the heap is to **panic on a double free with a stack scan** (`zCore/hal-impl/src/bare/lang.rs:40`); the correct fix for frames is to ignore it (the VMO layer already has reference counting). The two policies are different, so sharing a data structure blurred them.

`a72c20f6` / `56951dca` (`#1044`) therefore moved aarch64/riscv64 onto the **x86 pair**: `bitmap_allocator` for frames, `buddy_system_allocator` for the heap. `3f2c3f54` deleted the `customizable-buddy` vendor directory entirely.

## Pros and cons

### The current pair (bitmap frames + `buddy_system_allocator` heap)

*Pros*

- **Bounded frame operations.** The bitmap is a flat array: `BitAlloc` does O(1) bit tests via word operations, not a walk, and its maximum size (`BitAlloc16M` = 64 GiB) is explicit. Booting 128 MiB/64 MiB heap arenas is trivial.
- **Separation.** Heap pressure and frame pressure are independent; the heap cannot starve the frame pool and vice versa. The kernel's `-Z build-std=core,alloc` heap (Scudo metadata: ~11 GiB virtual, backed on demand) lives entirely in the 128 MiB x86_64 heap arena per `zCore/hal-impl/src/bare/memory.rs:11`.
- **Diagnostics.** The heap double-free path now panics with a bare-metal stack scan (`zCore/hal-impl/src/bare/lang.rs:11`), which is the only unwinder we have in no\_std.
- **libos reuse.** The same `BitAlloc` variants cover unit-test frames, driver MSI allocation, and page-state tracking with one dependency.

*Cons*

- **Two arenas to size.** The heap size is a static constant (`KERNEL_HEAP_SIZE` per arch); under-sizing it is an OOM at boot, over-sizing it wastes `.bss` (an aarch64 128 MiB `.bss` shifts the image over the initrd). The unified pool sized itself automatically from the RAM map.
- **External VMO/page-state memory.** Anything tracking per-page state (e.g. `vm/page_state.rs`) still needs its own `BitAlloc4K` on top.
- **Buddy fragmentation.** `buddy_system_allocator` can still fragment into many small blocks per order, but the cost is now *per order, heap-only* — the frame pool no longer contributes to the tail.

### The removed unified pool (`customizable-buddy`)

*What it offered*

- **One arena, automatic sizing.** Both heap and frames came from the same RAM map import; no static heap-size guessing.
- **Full buddy semantics.** Buddy split/coalesce is natural for frames (power-of-two pages), and the same structure served arbitrary heap sizes.

*Why it was dropped*

- **Long-list walks without a tail**, exacerbated by mixed heap+frame traffic — the measured 14k-node tail on the D2 boot. A separate frame pool fixed it.
- **Divergent error handling** for double free (heap: panic, frames: ignore) was awkward to encode in one structure.
- **Maintenance.** It was the only consumer of `customizable-buddy`; `buddy_system_allocator` is a near drop-in for the `linked-list-allocator` API already used by `LockedHeap`.

## Could they be combined?

*In theory:* a single buddy over a single arena is simpler — one place to fix, one set of tunable orders. The D2 performance problem shows when *not* to: when one order's tail is long and the workload mixes heap and frame traffic, every allocation of that order pays the walk.

*In practice:* the current two-arena design is the combination — the "combination" is the decision to **keep two disjoint allocators** and choose the right tool for each kind of allocation. A future unification would make sense only if:

1. a heap path needed variable-size frame allocation (it doesn't — frames are always pages), or
2. frames needed the heap's intrusive free-block metadata (they don't — a bit is cheaper), or
3. we switched to a single arena that is *explicitly* partitioned (e.g. a `BitAlloc` for frames plus a bump-allocator bootstrap for the heap, grown on demand) — which is just the current pair wearing one name.

If a simplification is wanted, the lever is not the allocator crates but the **diagnostics seam**: the per-arch `IrqLock` depth reporting and the bare-metal stack scan were added in lockstep with the allocator move, and live outside both allocators (`zCore/hal-impl/src/bare/lang.rs`, `zCore/lock/src/mutex.rs`). Those belong with any allocator.

## Where to look

- Pair wiring & heap sizing: `zCore/hal-impl/src/bare/memory.rs` (bare pair), `zCore/hal-impl/Cargo.toml:70` (patch), `zCore/hal-impl/src/bare/memory.rs:11` (128/64 MiB comment), `zCore/hal-impl/src/bare/lang.rs:11` (stack scan).
- Frame reuse everywhere: `zCore/hal-impl/src/libos/mem.rs:12`, `zCore/hal-impl/src/common/mem.rs:161`, `zCore/drivers/src/utils/id_allocator.rs:4`.
- In-kernel churn test that pins allocator behaviour: `zCore/zircon-tests/src/alloc_invariants.rs:212` (`mixed_size_churn_keeps_live_blocks_disjoint`).
- D2 evidence & fix PRs: `#1039` / `#1044` / `#1050` in `Cargo.toml:50` comments; merged tip `origin/master` (includes #1051).
