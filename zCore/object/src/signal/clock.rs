//! Zircon clock object.
//!
//! A clock maintains a synthetic timeline that can be read and adjusted.
//! The clock's time is computed from the monotonic clock via a linear
//! transformation: `clock_time = (mono - reference_mono) * rate + offset`.
//!
//! `zx_vmar_map_clock` mappings are backed by a single shared state
//! page per clock (see [`Clock::create_state_vmo`]); every successful
//! [`Clock::update`] republishes the transformation to it, so mapped
//! readers observe updates without remapping (issue #831).

use crate::kobject::*;
use crate::mutex::KernelMutex;
use core::sync::atomic::{fence, Ordering};
use hal_impl::timer::timer_now;
use lock::IrqLock;

/// Clock creation options.
pub const ZX_CLOCK_OPT_MONOTONIC: u64 = 1 << 0;
pub const ZX_CLOCK_OPT_CONTINUOUS: u64 = 1 << 1;
pub const ZX_CLOCK_OPT_AUTO_START: u64 = 1 << 2;
pub const ZX_CLOCK_OPT_BOOT: u64 = 1 << 3;
pub const ZX_CLOCK_OPT_MAPPABLE: u64 = 1 << 4;

/// All creation options.
pub const ZX_CLOCK_OPTS_ALL: u64 = ZX_CLOCK_OPT_MONOTONIC
    | ZX_CLOCK_OPT_CONTINUOUS
    | ZX_CLOCK_OPT_AUTO_START
    | ZX_CLOCK_OPT_BOOT
    | ZX_CLOCK_OPT_MAPPABLE;

/// Argument-structure version, in the high bits of the options field
/// (`ZX_CLOCK_ARGS_VERSION`). All `zx_clock_*` syscalls that take or
/// return a structure encode it here.
const ZX_CLOCK_ARGS_VERSION_SHIFT: u32 = 58;
const ZX_CLOCK_ARGS_VERSION_MASK: u64 = ((1u64 << 6) - 1) << ZX_CLOCK_ARGS_VERSION_SHIFT;

/// Length of the transformation struct at the start of the state page.
///
/// The struct has the same layout as the bytes returned by
/// [`Clock::get_details`] (`zx_clock_details_v1_t`-style):
///
/// - offset 0: options (u64)
/// - offset 8: mono_to_synthetic numerator (u32)
/// - offset 12: mono_to_synthetic denominator (u32)
/// - offset 16: mono_to_synthetic reference offset (i64)
/// - offset 24: mono_to_synthetic synthetic offset (i64)
/// - offset 32: error_bound (u64)
/// - offset 40: query_ticks (i64)
/// - offset 48: last_value_update_ticks (i64)
/// - offset 56: last_rate_adjust_update_ticks (i64)
const STATE_DETAILS_LEN: usize = 64;

/// Offset of the seqlock generation counter in the clock state page.
///
/// The last 8 bytes of the page hold the generation counter used by
/// mapped readers to detect in-progress updates (see
/// [`Clock::publish_state`]). Everything between the transformation
/// struct and the counter is zero padding.
const STATE_GEN_OFFSET: usize = hal::PAGE_SIZE - 8;

/// Shared clock state page backing `zx_vmar_map_clock` mappings.
struct ClockStatePage {
    /// The shared state VMO, created lazily on the first map. Every
    /// mapping of the clock maps this same VMO.
    vmo: Option<alloc::sync::Arc<crate::vm::VmObject>>,
    /// The clock generation currently published on the page. Updates
    /// snapshot their state before publishing, so a late publisher
    /// with an older snapshot must not overwrite a newer publication.
    published_generation: u64,
}

/// A Zircon clock kernel object.
pub struct Clock {
    base: KObjectBase,
    inner: IrqLock<ClockInner>,
    /// Options set at creation time.
    options: u64,
    /// Shared state page for `zx_vmar_map_clock` (issue #831).
    state: KernelMutex<ClockStatePage>,
}

impl_kobject!(Clock);

struct ClockInner {
    /// Whether the clock has been started (produces valid readings).
    started: bool,
    /// Minimum value the clock may ever report. A clock that has not
    /// been started reports this value (0 unless set at creation).
    backstop_time: i64,
    /// The monotonic time at the last update.
    reference_mono: i64,
    /// The clock value at `reference_mono`.
    synthetic_offset: i64,
    /// Rate adjustment: synthetic ticks per monotonic tick, as a ratio.
    /// Default 1/1 (no adjustment). Stored as (numerator, denominator).
    rate_num: u32,
    rate_den: u32,
    /// Error bound in nanoseconds (0 = unknown).
    error_bound: u64,
    /// Generation counter (incremented on each update). Also orders
    /// publications to the shared state page (see `published_generation`);
    /// u64 so the "publish only newer" check survives practically
    /// unbounded updates.
    generation: u64,
}

impl Default for ClockInner {
    fn default() -> Self {
        ClockInner {
            started: false,
            backstop_time: 0,
            reference_mono: 0,
            synthetic_offset: 0,
            rate_num: 1,
            rate_den: 1,
            error_bound: u64::MAX, // ZX_CLOCK_UNKNOWN_ERROR
            generation: 0,
        }
    }
}

impl Clock {
    /// Create a new clock with the given options.
    pub fn new(options: u64) -> ZxResult<Self> {
        Self::with_backstop(options, 0)
    }

    /// Create a new clock with the given options and backstop time.
    ///
    /// `options` may carry the argument-structure version in its high
    /// bits (`ZX_CLOCK_ARGS_VERSION`), as `zx_clock_create` does; the
    /// version is stripped before the option bits are interpreted.
    pub fn with_backstop(options: u64, backstop_time: i64) -> ZxResult<Self> {
        let version = (options & ZX_CLOCK_ARGS_VERSION_MASK) >> ZX_CLOCK_ARGS_VERSION_SHIFT;
        if version > 1 {
            return Err(ZxError::INVALID_ARGS);
        }
        let options = options & !ZX_CLOCK_ARGS_VERSION_MASK;
        if options & !ZX_CLOCK_OPTS_ALL != 0 || backstop_time < 0 {
            return Err(ZxError::INVALID_ARGS);
        }
        let auto_start = options & ZX_CLOCK_OPT_AUTO_START != 0;
        let now = timer_now().as_nanos() as i64;
        // zx_clock_create: an AUTO_START clock may not be configured
        // with a backstop beyond the current reference time (it would
        // start below its own backstop).
        if auto_start && backstop_time > now {
            return Err(ZxError::INVALID_ARGS);
        }
        let inner = ClockInner {
            started: auto_start,
            backstop_time,
            // zx_clock_create: "initially, the clock is a clone of
            // clock monotonic, which makes the transformation ...
            // the identity function". So an auto-start clock reports
            // synthetic == monotonic from the moment it is created; a
            // zero synthetic_offset would report ~0, below its own
            // backstop.
            reference_mono: if auto_start { now } else { 0 },
            synthetic_offset: if auto_start { now } else { 0 },
            ..Default::default()
        };
        let clock = Clock {
            base: KObjectBase::new(),
            inner: IrqLock::new(inner),
            options,
            state: KernelMutex::new(ClockStatePage {
                vmo: None,
                published_generation: 0,
            }),
        };
        if auto_start {
            clock.base.signal_set(Signal::CLOCK_STARTED);
        }
        Ok(clock)
    }

    /// Read the current clock value.
    ///
    /// Returns the synthetic time based on the clock's transformation.
    /// A clock that has not been started reports its backstop time
    /// (0 unless configured at creation) — `zx_clock_read` documents
    /// this explicitly; it is not an error. Components read the UTC
    /// clock before it is started by the time source, so returning
    /// BAD_STATE here aborts them (issue #523 D2).
    pub fn read(&self) -> ZxResult<i64> {
        let inner = self.inner.lock();
        if !inner.started {
            return Ok(inner.backstop_time);
        }
        let mono_now = timer_now().as_nanos() as i64;
        let elapsed = mono_now - inner.reference_mono;
        let adjusted = if inner.rate_num == inner.rate_den {
            elapsed
        } else {
            elapsed * inner.rate_num as i64 / inner.rate_den as i64
        };
        Ok(inner.synthetic_offset + adjusted)
    }

    /// Update the clock's transformation.
    ///
    /// `args` layout (from Fuchsia `zx_clock_update_args_v2_t`):
    /// - offset 0: rate_adjust (i32) -- ppm adjustment (ignored if not in options)
    /// - offset 4: padding
    /// - offset 8: synthetic_value (i64) -- new clock value
    /// - offset 16: reference_value (i64) -- monotonic reference point
    /// - offset 24: error_bound (u64) -- error bound in ns
    pub fn update(&self, options: u64, args: &[u8]) -> ZxResult {
        // Option bits indicate which fields are valid.
        const OPT_VALUE: u64 = 1 << 0;
        const OPT_RATE: u64 = 1 << 1;
        const OPT_ERROR: u64 = 1 << 2;
        const OPT_REFERENCE: u64 = 1 << 3;

        if args.len() < 32 {
            return Err(ZxError::INVALID_ARGS);
        }

        let (details, generation) = {
            let mut inner = self.inner.lock();

            if options & OPT_VALUE != 0 {
                let value = i64::from_le_bytes(args[8..16].try_into().unwrap());
                // zx_clock_update: "any attempt to set the clock's value
                // to something less than the backstop time will fail
                // with ZX_ERR_INVALID_ARGS". Validate before mutating
                // or publishing anything.
                if value < inner.backstop_time {
                    return Err(ZxError::INVALID_ARGS);
                }
                inner.synthetic_offset = value;
            }

            if options & OPT_REFERENCE != 0 {
                let reference = i64::from_le_bytes(args[16..24].try_into().unwrap());
                inner.reference_mono = reference;
            } else if options & OPT_VALUE != 0 {
                // If setting value without reference, use current monotonic
                inner.reference_mono = timer_now().as_nanos() as i64;
            }

            if options & OPT_RATE != 0 {
                let rate_ppm = i32::from_le_bytes(args[0..4].try_into().unwrap());
                // rate_adjust is in PPM: actual_rate = 1 + rate_ppm / 1_000_000
                // Store as ratio: num = 1_000_000 + rate_ppm, den = 1_000_000
                inner.rate_num = (1_000_000i64 + rate_ppm as i64) as u32;
                inner.rate_den = 1_000_000;
            }

            if options & OPT_ERROR != 0 {
                let error = u64::from_le_bytes(args[24..32].try_into().unwrap());
                inner.error_bound = error;
            }

            // Start the clock on first update if not auto-started.
            if !inner.started {
                inner.started = true;
                if options & OPT_REFERENCE == 0 && options & OPT_VALUE == 0 {
                    inner.reference_mono = timer_now().as_nanos() as i64;
                }
            }

            inner.generation = inner.generation.wrapping_add(1);
            // Snapshot the new state for publication to the shared
            // page. Taken while still holding `inner` so the snapshot
            // matches this update's generation exactly.
            (
                Self::details_bytes(&inner, self.options, timer_now().as_nanos() as i64),
                inner.generation,
            )
        }; // `inner` released here: publication takes the VMO's kernel
           // mutex, which may yield and must not run under the spinlock.

        // Publish the new transformation to the shared state page so
        // mapped readers observe this update without remapping
        // (issue #831).
        let publish_result = self.publish_state(&details, generation);

        // The signal reflects the clock state change itself (which did
        // happen), so fire it even if publication failed; readers of a
        // failed publication fall back to `zx_clock_read` (the page's
        // generation is left odd, marking it mid-update).
        self.base.signal_set(Signal::CLOCK_STARTED);

        publish_result?;

        Ok(())
    }

    /// Create the VMO containing the clock's transformation state.
    ///
    /// The VMO is created once per clock and shared by every
    /// `zx_vmar_map_clock` mapping, and each successful
    /// [`Clock::update`] republishes the transformation to it (see
    /// [`Clock::publish_state`]). This matches Fuchsia, where the
    /// clock's transformation lives directly in the mapped page and
    /// updates are published to it under a seqlock.
    ///
    /// The entire page is zero-filled first, then the transformation
    /// struct and the generation counter are written on top. This
    /// ensures all padding bytes are zero (preventing kernel memory
    /// leakage; see the `MappableClockPaddingLeak` test).
    pub fn create_state_vmo(&self) -> ZxResult<alloc::sync::Arc<crate::vm::VmObject>> {
        // Fast path: the shared page already exists.
        {
            let state = self.state.lock();
            if let Some(vmo) = state.vmo.as_ref() {
                return Ok(vmo.clone());
            }
        }
        // Slow path: create the page. All creation work happens under
        // `state`, so a racing update either mutated before the
        // snapshot below (its state is included) or publishes after
        // the page is registered (it finds the VMO and republishes).
        let mut state = self.state.lock();
        if let Some(vmo) = state.vmo.as_ref() {
            return Ok(vmo.clone()); // raced with another creator
        }
        // Snapshot the current state under `inner`, inside `state`, so
        // the page registers with state that is current as of
        // registration.
        let (details, generation) = {
            let inner = self.inner.lock();
            let mono_now = timer_now().as_nanos() as i64;
            (
                Self::details_bytes(&inner, self.options, mono_now),
                inner.generation,
            )
        };
        let mut page = [0u8; hal::PAGE_SIZE];
        page[..STATE_DETAILS_LEN].copy_from_slice(&details);
        page[STATE_GEN_OFFSET..].copy_from_slice(&(generation * 2).to_le_bytes());
        let vmo = crate::vm::VmObject::new_paged(1);
        vmo.write(0, &page)?;
        vmo.set_name("clock-state");
        state.vmo = Some(vmo.clone());
        state.published_generation = generation;
        Ok(vmo)
    }

    /// Publish `details` at `generation` to the shared state page.
    ///
    /// Uses a seqlock protocol, like Fuchsia's `fasttime`
    /// `ClockTransformation` which lives directly in the mapped page:
    ///
    /// 1. Write an odd generation — marks an update in progress.
    /// 2. Write the transformation struct.
    /// 3. Write an even generation — marks the update complete.
    ///
    /// A reader loads the generation, reads the struct, and re-loads
    /// the generation; if either load was odd, or the two loads
    /// differ, the read raced with an update and must be retried
    /// (after bounded retries, fall back to `zx_clock_read` /
    /// `zx_clock_get_details`).
    ///
    /// Publication is skipped when no page exists yet (no mappings),
    /// and when a newer generation is already on the page (a racing
    /// update snapshotted and published after this one). If a write
    /// fails midway the generation is left odd, so readers never
    /// consume a torn struct; the error is propagated to the updater.
    fn publish_state(&self, details: &[u8; STATE_DETAILS_LEN], generation: u64) -> ZxResult {
        let mut state = self.state.lock();
        let Some(vmo) = state.vmo.as_ref() else {
            return Ok(()); // no mappings — nothing to publish
        };
        if generation < state.published_generation {
            // A newer update already published; don't overwrite it
            // with this older snapshot.
            return Ok(());
        }
        let even = generation * 2;
        let odd = even | 1;
        // The `SeqCst` fences order the generation marks against the
        // struct stores on weakly-ordered machines; the reader side
        // mirrors them with its own fences.
        vmo.write(STATE_GEN_OFFSET, &odd.to_le_bytes())?;
        fence(Ordering::SeqCst);
        vmo.write(0, details)?;
        fence(Ordering::SeqCst);
        vmo.write(STATE_GEN_OFFSET, &even.to_le_bytes())?;
        state.published_generation = generation;
        Ok(())
    }

    /// Get detailed clock information.
    ///
    /// Returns a `zx_clock_details_v1_t` struct (64 bytes).
    pub fn get_details(&self) -> ZxResult<[u8; 64]> {
        let inner = self.inner.lock();
        let mono_now = timer_now().as_nanos() as i64;
        Ok(Self::details_bytes(&inner, self.options, mono_now))
    }

    /// Serialize the clock's transformation into
    /// `zx_clock_details_v1_t`-layout bytes.
    ///
    /// `mono_now` is the reference instant for `query_ticks`; callers
    /// choose it (query time for `get_details`, publication time for
    /// the shared page).
    fn details_bytes(inner: &ClockInner, options: u64, mono_now: i64) -> [u8; 64] {
        // An unstarted clock reports a constant backstop time. Publish
        // that as the transformation (zero rate, offset = backstop) so
        // a mapped reader computes the same value as `zx_clock_read`
        // instead of monotonic time. Once started, the live rate and
        // offsets are published.
        let (rate_num, rate_den, reference, synthetic) = if inner.started {
            (
                inner.rate_num,
                inner.rate_den,
                inner.reference_mono,
                inner.synthetic_offset,
            )
        } else {
            (0, 1, inner.reference_mono, inner.backstop_time)
        };
        let mut details = [0u8; 64];
        // options (u64) at offset 0
        details[0..8].copy_from_slice(&options.to_le_bytes());
        // mono_to_synthetic numerator (u32) at offset 8
        details[8..12].copy_from_slice(&rate_num.to_le_bytes());
        // mono_to_synthetic denominator (u32) at offset 12
        details[12..16].copy_from_slice(&rate_den.to_le_bytes());
        // mono_to_synthetic reference offset (i64) at offset 16
        details[16..24].copy_from_slice(&reference.to_le_bytes());
        // mono_to_synthetic synthetic offset (i64) at offset 24
        details[24..32].copy_from_slice(&synthetic.to_le_bytes());
        // error_bound (u64) at offset 32
        details[32..40].copy_from_slice(&inner.error_bound.to_le_bytes());
        // query_ticks (i64) at offset 40
        details[40..48].copy_from_slice(&mono_now.to_le_bytes());
        // last_value_update_ticks (i64) at offset 48
        details[48..56].copy_from_slice(&inner.reference_mono.to_le_bytes());
        // last_rate_adjust_update_ticks (i64) at offset 56
        details[56..64].copy_from_slice(&inner.reference_mono.to_le_bytes());
        details
    }
}

#[cfg(test)]
#[serial_test::parallel]
mod tests {
    use super::*;

    #[test]
    fn create_and_read() {
        // Create an auto-start clock so it is readable immediately.
        let clock = Clock::new(ZX_CLOCK_OPT_AUTO_START).expect("failed to create clock");
        let val = clock.read().expect("failed to read clock");
        assert!(val >= 0, "clock value should be non-negative: {}", val);
    }

    #[test]
    fn read_before_start_returns_backstop() {
        // Per zx_clock_read: immediately after creation a clock has
        // not been started, and reads return the configured backstop
        // time (0 by default) — not an error.
        let clock = Clock::new(0).unwrap();
        assert_eq!(clock.read().unwrap(), 0);

        let clock = Clock::with_backstop(0, 1_000).unwrap();
        assert_eq!(clock.read().unwrap(), 1_000);

        // Once started it reports the synthetic timeline instead.
        clock.update(1 << 0, &update_args_value(5_000)).unwrap();
        assert!(clock.read().unwrap() >= 5_000);
    }

    #[test]
    fn auto_start_is_identity_and_rejects_future_backstop() {
        // zx_clock_create: an AUTO_START clock is initially a clone of
        // clock monotonic (identity transformation)...
        let before = timer_now().as_nanos() as i64;
        let clock = Clock::new(ZX_CLOCK_OPT_AUTO_START).unwrap();
        let value = clock.read().unwrap();
        let after = timer_now().as_nanos() as i64;
        assert!(
            (before..=after).contains(&value),
            "AUTO_START clock must read monotonic time ({before}..={after}), got {value}"
        );

        // ...and a backstop greater than the current reference time is
        // INVALID_ARGS for AUTO_START.
        let future = timer_now().as_nanos() as i64 + 60_000_000_000;
        assert_eq!(
            Clock::with_backstop(ZX_CLOCK_OPT_AUTO_START, future).unwrap_err(),
            ZxError::INVALID_ARGS
        );
        // A backstop in the past is fine, and the clock starts at the
        // reference time (never below its backstop).
        let clock = Clock::with_backstop(ZX_CLOCK_OPT_AUTO_START, 1_000).unwrap();
        assert!(clock.read().unwrap() >= 1_000);
    }

    #[test]
    fn unstarted_mappable_clock_publishes_its_backstop() {
        // read() returns the backstop before start; the serialized
        // transformation (mapped page / get_details) must agree: zero
        // rate, synthetic offset = backstop.
        let clock = Clock::with_backstop(ZX_CLOCK_OPT_MAPPABLE, 1_000).unwrap();
        let details = clock.get_details().unwrap();
        assert_eq!(u32::from_le_bytes(details[8..12].try_into().unwrap()), 0);
        assert_eq!(u32::from_le_bytes(details[12..16].try_into().unwrap()), 1);
        assert_eq!(
            i64::from_le_bytes(details[24..32].try_into().unwrap()),
            1_000
        );
        assert_eq!(clock.read().unwrap(), 1_000);
        // Once started, the live rate is published again.
        clock.update(1 << 0, &update_args_value(2_000)).unwrap();
        let details = clock.get_details().unwrap();
        assert_eq!(u32::from_le_bytes(details[8..12].try_into().unwrap()), 1);
    }

    #[test]
    fn update_below_backstop_is_rejected() {
        let clock = Clock::with_backstop(0, 1_000).unwrap();
        // Setting the value below the backstop is INVALID_ARGS...
        assert_eq!(
            clock.update(1 << 0, &update_args_value(999)).unwrap_err(),
            ZxError::INVALID_ARGS
        );
        // ...and leaves the clock unstarted (nothing was published).
        assert_eq!(clock.read().unwrap(), 1_000);
        // At or above the backstop is accepted and starts the clock.
        assert!(clock.update(1 << 0, &update_args_value(1_000)).is_ok());
        assert!(clock.read().unwrap() >= 1_000);
    }

    #[test]
    fn boot_and_mappable_options_are_accepted() {
        // component_manager creates its UTC clock as
        // `ZX_CLOCK_ARGS_VERSION(1) | ZX_CLOCK_OPT_BOOT | ZX_CLOCK_OPT_MAPPABLE`.
        let options = (1u64 << 58) | ZX_CLOCK_OPT_BOOT | ZX_CLOCK_OPT_MAPPABLE;
        let clock = Clock::new(options).expect("boot/mappable clock must be accepted");
        // The version bits are not option bits.
        assert_eq!(clock.options, ZX_CLOCK_OPT_BOOT | ZX_CLOCK_OPT_MAPPABLE);
        assert_eq!(clock.read().unwrap(), 0);
    }

    #[test]
    fn unknown_option_or_version_is_rejected() {
        // Version 2 does not exist.
        assert_eq!(Clock::new(2u64 << 58).unwrap_err(), ZxError::INVALID_ARGS);
        // Bit 5 is not a creation option.
        assert_eq!(Clock::new(1 << 5).unwrap_err(), ZxError::INVALID_ARGS);
    }

    #[test]
    fn get_details() {
        let clock = Clock::new(0).unwrap();
        let details = clock.get_details().expect("get_details failed");
        // First 8 bytes = options (should be 0 for default clock)
        let options = u64::from_le_bytes(details[0..8].try_into().unwrap());
        assert_eq!(options, 0);
        // An unstarted clock publishes a constant backstop (rate 0/1);
        // the live 1/1 rate appears once it is started.
        let rate_num = u32::from_le_bytes(details[8..12].try_into().unwrap());
        assert_eq!(rate_num, 0);
        let rate_den = u32::from_le_bytes(details[12..16].try_into().unwrap());
        assert_eq!(rate_den, 1);
        clock.update(1 << 0, &[0u8; 32]).unwrap();
        let details = clock.get_details().unwrap();
        assert_eq!(
            u32::from_le_bytes(details[8..12].try_into().unwrap()),
            1,
            "a started clock publishes its live rate"
        );
    }

    /// Build a `zx_clock_update_args_v2_t` buffer setting a synthetic
    /// value (options = VALUE_VALID).
    fn update_args_value(value: i64) -> [u8; 32] {
        let mut args = [0u8; 32];
        args[8..16].copy_from_slice(&value.to_le_bytes());
        args
    }

    /// Read the synthetic offset field from a clock state page.
    fn page_synthetic_offset(page: &[u8]) -> i64 {
        i64::from_le_bytes(page[24..32].try_into().unwrap())
    }

    /// Read the seqlock generation counter from a clock state page.
    fn page_generation(page: &[u8]) -> u64 {
        let off = page.len() - 8;
        u64::from_le_bytes(page[off..off + 8].try_into().unwrap())
    }

    /// Issue #831: all mappings of a clock share one state VMO
    /// (instead of a private snapshot per map).
    #[test]
    fn state_vmo_is_shared() {
        let clock = Clock::new(0).unwrap();
        let vmo1 = clock.create_state_vmo().unwrap();
        let vmo2 = clock.create_state_vmo().unwrap();
        assert!(
            alloc::sync::Arc::ptr_eq(&vmo1, &vmo2),
            "state VMO must be shared, not a per-map copy"
        );
    }

    /// Issue #831: a successful update republishes the transformation
    /// to the shared state page, so a reader holding a mapping sees
    /// the new state without remapping.
    #[test]
    fn state_vmo_sees_updates() {
        let clock = Clock::new(0).unwrap();
        // Start the clock at 1000.
        clock.update(1 << 0, &update_args_value(1000)).unwrap();
        let vmo = clock.create_state_vmo().unwrap();
        let mut page = [0u8; hal::PAGE_SIZE];
        vmo.read(0, &mut page).unwrap();
        assert_eq!(page_synthetic_offset(&page), 1000);
        let gen1 = page_generation(&page);
        assert_eq!(gen1 % 2, 0, "generation must be even (stable) at rest");

        // Update again — the page must follow without remapping.
        clock.update(1 << 0, &update_args_value(2000)).unwrap();
        let mut page = [0u8; hal::PAGE_SIZE];
        vmo.read(0, &mut page).unwrap();
        assert_eq!(
            page_synthetic_offset(&page),
            2000,
            "mapped state page is stale after update (issue #831)"
        );
        let gen2 = page_generation(&page);
        assert_eq!(gen2 % 2, 0, "generation must be even (stable) at rest");
        assert!(gen2 > gen1, "generation must increase across updates");

        // The syscall view and the mapped page must agree.
        assert!(clock.read().unwrap() >= 2000);
    }

    /// Mapping the clock before any update, then updating: the page
    /// follows the update.
    #[test]
    fn state_vmo_created_before_update() {
        let clock = Clock::new(0).unwrap();
        let vmo = clock.create_state_vmo().unwrap();
        let mut page = [0u8; hal::PAGE_SIZE];
        vmo.read(0, &mut page).unwrap();
        assert_eq!(page_synthetic_offset(&page), 0);
        assert_eq!(
            page_generation(&page),
            0,
            "fresh clock publishes generation 0"
        );

        clock.update(1 << 0, &update_args_value(1234)).unwrap();
        vmo.read(0, &mut page).unwrap();
        assert_eq!(page_synthetic_offset(&page), 1234);
    }

    /// The padding between the transformation struct and the
    /// generation counter stays zero across updates (no kernel data
    /// leaks through the shared page).
    #[test]
    fn state_vmo_padding_stays_zero() {
        let clock = Clock::new(0).unwrap();
        clock.update(1 << 0, &update_args_value(1000)).unwrap();
        let vmo = clock.create_state_vmo().unwrap();
        for value in 2000..2003 {
            clock.update(1 << 0, &update_args_value(value)).unwrap();
        }
        let mut page = [0u8; hal::PAGE_SIZE];
        vmo.read(0, &mut page).unwrap();
        for (i, &b) in page[STATE_DETAILS_LEN..hal::PAGE_SIZE - 8]
            .iter()
            .enumerate()
        {
            assert_eq!(
                b,
                0,
                "padding byte at offset {} must stay zero (no kernel data leaks)",
                STATE_DETAILS_LEN + i
            );
        }
    }
}
