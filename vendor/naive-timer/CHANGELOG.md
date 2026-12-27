# Changelog
All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.2.0] - 2021-08-08

### Changed

- Replace `BTreeMap` with `BinaryHeap`, which is better in terms of cache locality.

## [0.1.0] - 2020-06-24

### Added

- A `BTreeMap`-based naive timer.

## 0.2.0-zcore1 (vendored, 2026-12-27)

- `Timer::add` now returns a `TimerHandle` (a per-`Timer` monotonic id).
- `Timer::cancel(handle) -> bool` removes an armed entry eagerly
  (heap rebuild, O(live entries)); returns `false` if it had already
  expired or been cancelled (idempotent).
- `add`/`expire`/`next` semantics unchanged.
- Motivated by zCore issue #1048: `zx_timer_set` replacing a pending
  deadline (and `zx_timer_cancel`) left the previously armed entry in
  the heap — silent per-expiry callback overhead plus unbounded heap
  growth under timer churn.
