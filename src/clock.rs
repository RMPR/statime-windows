//! Implementation of the abstract clock for the windows platform

use std::sync::atomic::{AtomicI32, Ordering};

use statime::{
    config::{LeapIndicator, TimePropertiesDS},
    time::{Duration, Time},
    Clock, OverlayClock, SharedClock,
};
use windows_sys::Win32::{
    Foundation::{CloseHandle, GetLastError, ERROR_NOT_ALL_ASSIGNED, FILETIME, HANDLE, LUID},
    Security::{
        AdjustTokenPrivileges, LookupPrivilegeValueW, LUID_AND_ATTRIBUTES, SE_PRIVILEGE_ENABLED,
        SE_SYSTEMTIME_NAME, TOKEN_ADJUST_PRIVILEGES, TOKEN_PRIVILEGES, TOKEN_QUERY,
    },
    System::{
        Performance::{QueryPerformanceCounter, QueryPerformanceFrequency},
        SystemInformation::{
            GetSystemTimeAdjustmentPrecise, GetSystemTimePreciseAsFileTime,
            SetSystemTimeAdjustmentPrecise,
        },
        Threading::{GetCurrentProcess, OpenProcessToken},
    },
};

use crate::socket::Timestamp;

#[link(name = "ntdll")]
extern "system" {
    /// Sets the system time with the full 100ns resolution of the system
    /// clock. The documented `SetSystemTime` only has millisecond resolution,
    /// which is not sufficient for our purposes.
    fn NtSetSystemTime(system_time: *const i64, previous_time: *mut i64) -> i32;
    fn RtlNtStatusToDosError(status: i32) -> u32;
}

/// Number of 100ns intervals between the windows epoch (1601-01-01) and the
/// unix epoch (1970-01-01)
const UNIX_EPOCH_AS_FILETIME: u64 = 116_444_736_000_000_000;

/// The difference between TAI and UTC since 2017-01-01. No leap second has been
/// scheduled since.
pub const DEFAULT_TAI_OFFSET: i32 = 37;

/// Offset between TAI and UTC in seconds.
///
/// Windows has no equivalent of the linux CLOCK_TAI, nor of the TAI offset
/// maintained by the linux kernel, so we keep track of it within the process.
/// It starts out at the configured value, and is updated as soon as a PTP time
/// source tells us the actual offset.
static TAI_OFFSET: AtomicI32 = AtomicI32::new(DEFAULT_TAI_OFFSET);

/// The windows system clock, exposed on the TAI timescale
#[derive(Debug, Clone)]
pub struct WindowsClock {
    _private: (),
}

impl WindowsClock {
    /// The system clock, on the TAI timescale.
    pub const CLOCK_TAI: Self = Self { _private: () };

    /// Enable the privilege needed to change the system time for the current
    /// process. The user running the process must hold the `Change the system
    /// time` user right, which is the case for an elevated administrator and
    /// for the LocalSystem and LocalService accounts.
    pub fn enable_adjustment_privilege() -> std::io::Result<()> {
        let mut token: HANDLE = std::ptr::null_mut();
        // Safety: token is a valid pointer for the output
        if unsafe {
            OpenProcessToken(
                GetCurrentProcess(),
                TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY,
                &mut token,
            )
        } == 0
        {
            return Err(std::io::Error::last_os_error());
        }

        let result = (|| {
            let mut luid = LUID {
                LowPart: 0,
                HighPart: 0,
            };
            // Safety: SE_SYSTEMTIME_NAME is a valid nul terminated string, and luid a
            // valid pointer for the output
            if unsafe { LookupPrivilegeValueW(std::ptr::null(), SE_SYSTEMTIME_NAME, &mut luid) }
                == 0
            {
                return Err(std::io::Error::last_os_error());
            }

            let privileges = TOKEN_PRIVILEGES {
                PrivilegeCount: 1,
                Privileges: [LUID_AND_ATTRIBUTES {
                    Luid: luid,
                    Attributes: SE_PRIVILEGE_ENABLED,
                }],
            };

            // Safety: token is a valid token handle, and privileges a valid
            // TOKEN_PRIVILEGES structure
            if unsafe {
                AdjustTokenPrivileges(
                    token,
                    0,
                    &privileges,
                    0,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                )
            } == 0
            {
                return Err(std::io::Error::last_os_error());
            }

            // AdjustTokenPrivileges succeeds even when the privilege was not assigned
            // Safety: always safe to call
            if unsafe { GetLastError() } == ERROR_NOT_ALL_ASSIGNED {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "the current user is not allowed to change the system time",
                ));
            }

            Ok(())
        })();

        // Safety: token is a valid handle that we own
        unsafe { CloseHandle(token) };

        result
    }

    /// Set the offset between TAI and UTC (in seconds) to use until a PTP time
    /// source provides one.
    pub fn set_tai_offset(offset: i32) {
        TAI_OFFSET.store(offset, Ordering::Relaxed);
    }

    /// The current offset between TAI and UTC, in seconds
    pub fn get_tai_offset(&self) -> i32 {
        TAI_OFFSET.load(Ordering::Relaxed)
    }

    /// Convert a value of the performance counter into the time the system
    /// clock had at that moment.
    pub fn timestamp_to_time(&self, timestamp: Timestamp) -> Time {
        let (counter_now, utc_now) = counter_and_utc();

        // The timestamp will usually be in the (very recent) past, but allow for
        // ones in the future as well.
        let elapsed_ticks = counter_now as i128 - timestamp.counter as i128;
        let elapsed_nanos = elapsed_ticks * 1_000_000_000 / counter_frequency() as i128;

        let tai_nanos =
            utc_now as i128 * 100 - elapsed_nanos + self.get_tai_offset() as i128 * 1_000_000_000;

        Time::from_fixed_nanos(tai_nanos.max(0))
    }

    /// Run the system clock at its nominal frequency again, and allow windows
    /// to make its own adjustments.
    pub fn reset_frequency(&self) -> std::io::Result<()> {
        // Safety: always safe to call
        if unsafe { SetSystemTimeAdjustmentPrecise(0, 1) } == 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }
}

/// The current value of the performance counter.
pub(crate) fn counter_now() -> u64 {
    let mut counter = 0i64;
    // Safety: counter is a valid pointer. This function cannot fail on any supported
    // version of windows.
    unsafe { QueryPerformanceCounter(&mut counter) };
    counter as u64
}

/// Frequency of the performance counter in ticks per second
fn counter_frequency() -> u64 {
    let mut frequency = 0i64;
    // Safety: frequency is a valid pointer. This function cannot fail on any
    // supported version of windows.
    unsafe { QueryPerformanceFrequency(&mut frequency) };
    frequency as u64
}

/// Current UTC time of the system clock, in 100ns intervals since the unix
/// epoch.
fn utc_now() -> u64 {
    let mut filetime = FILETIME {
        dwLowDateTime: 0,
        dwHighDateTime: 0,
    };
    // Safety: filetime is a valid pointer
    unsafe { GetSystemTimePreciseAsFileTime(&mut filetime) };

    let raw = ((filetime.dwHighDateTime as u64) << 32) | filetime.dwLowDateTime as u64;
    raw.saturating_sub(UNIX_EPOCH_AS_FILETIME)
}

/// Get a value of the performance counter and the UTC time of the system clock
/// (in 100ns intervals since the unix epoch) that belong to the same instant.
fn counter_and_utc() -> (u64, u64) {
    let mut best = (0, 0);
    let mut best_width = u64::MAX;

    // We can be interrupted between the calls, so try a few times and take the
    // attempt for which the calls were closest together.
    for _ in 0..3 {
        let before = counter_now();
        let utc = utc_now();
        let after = counter_now();

        let width = after.saturating_sub(before);
        if width < best_width {
            best_width = width;
            best = (before + width / 2, utc);
        }
    }

    best
}

/// How far the system clock is ahead of the performance counter, in 100ns
/// intervals. Only differences between values returned are meaningful.
fn clock_ahead_of_counter() -> i128 {
    let (counter, utc) = counter_and_utc();
    utc as i128 - counter as i128 * 10_000_000 / counter_frequency() as i128
}

/// Largest error of a step (in 100ns intervals) we try to correct for. Anything
/// larger is not caused by the time it takes to set the clock.
const MAX_STEP_CORRECTION: i64 = 10_000;

/// Move the system clock by the given number of 100ns intervals.
fn set_utc_relative(offset: i64) -> std::io::Result<()> {
    let new_utc = (utc_now() + UNIX_EPOCH_AS_FILETIME) as i64 + offset;

    // Safety: new_utc is a valid pointer, and the previous time is optional.
    let status = unsafe { NtSetSystemTime(&new_utc, std::ptr::null_mut()) };
    if status < 0 {
        // Safety: always safe to call
        let error = unsafe { RtlNtStatusToDosError(status) };
        return Err(std::io::Error::from_raw_os_error(error as i32));
    }

    Ok(())
}

fn time_from_utc(utc: u64, tai_offset: i32) -> Time {
    Time::from_fixed_nanos((utc as i128 * 100 + tai_offset as i128 * 1_000_000_000).max(0))
}

impl Clock for WindowsClock {
    type Error = std::io::Error;

    fn now(&self) -> Time {
        time_from_utc(utc_now(), self.get_tai_offset())
    }

    fn set_frequency(&mut self, freq: f64) -> Result<Time, Self::Error> {
        log::trace!("Setting clock frequency to {:e}ppm", freq);

        let mut adjustment = 0u64;
        let mut increment = 0u64;
        let mut disabled = 0;
        // Safety: all three are valid pointers for the output
        if unsafe { GetSystemTimeAdjustmentPrecise(&mut adjustment, &mut increment, &mut disabled) }
            == 0
        {
            return Err(std::io::Error::last_os_error());
        }

        // The clock runs at its nominal frequency when the adjustment equals the
        // increment. The adjustment is the rate at which windows assumes the clock
        // to be updated, so a larger adjustment results in a slower clock.
        let adjustment = (increment as f64 / (1.0 + freq / 1e6)).round();
        if !adjustment.is_finite() || adjustment < 1.0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "frequency out of range",
            ));
        }

        // Safety: always safe to call
        if unsafe { SetSystemTimeAdjustmentPrecise(adjustment as u64, 0) } == 0 {
            return Err(std::io::Error::last_os_error());
        }

        Ok(self.now())
    }

    fn step_clock(&mut self, time_offset: Duration) -> Result<Time, Self::Error> {
        let offset_nanos: i128 = time_offset.nanos_rounded();

        log::trace!("Stepping clock {:e}ns", offset_nanos as f64);

        // The system clock has a resolution of 100ns, round to nearest.
        let offset: i64 = (offset_nanos + 50)
            .div_euclid(100)
            .try_into()
            .expect("Unexpected jump larger than 2^63 * 100 nanoseconds");

        let before = clock_ahead_of_counter();
        set_utc_relative(offset)?;
        let after = clock_ahead_of_counter();

        // Setting the clock takes some time (tens of microseconds), which the clock
        // ends up being behind after the step. Correct for that with a second small
        // step, which we assume takes just as long as the first one.
        let error = (after - before) as i64 - offset;
        if error != 0 && error.abs() < MAX_STEP_CORRECTION {
            set_utc_relative(-2 * error)?;
        }

        Ok(self.now())
    }

    fn set_properties(&mut self, time_properties: &TimePropertiesDS) -> Result<(), Self::Error> {
        if let Some(offset) = time_properties.utc_offset() {
            let previous = TAI_OFFSET.swap(offset as i32, Ordering::Relaxed);
            if previous != offset as i32 {
                log::info!(
                    "Offset between TAI and UTC changed from {previous} to {offset} seconds"
                );
            }
        }

        // Windows handles leap seconds by itself (based on its own configuration),
        // and offers no way to announce one to the kernel.
        if time_properties.leap_indicator() != LeapIndicator::NoLeap {
            log::debug!("Ignoring leap second announcement: not supported on windows");
        }

        Ok(())
    }
}

pub trait PortTimestampToTime {
    fn port_timestamp_to_time(&self, ts: Timestamp) -> Time;
}

impl PortTimestampToTime for WindowsClock {
    fn port_timestamp_to_time(&self, ts: Timestamp) -> Time {
        self.timestamp_to_time(ts)
    }
}

impl PortTimestampToTime for OverlayClock<WindowsClock> {
    fn port_timestamp_to_time(&self, ts: Timestamp) -> Time {
        let roclock_time = self.underlying().port_timestamp_to_time(ts);
        self.time_from_underlying(roclock_time)
    }
}

impl PortTimestampToTime for SharedClock<OverlayClock<WindowsClock>> {
    fn port_timestamp_to_time(&self, ts: Timestamp) -> Time {
        self.0.lock().unwrap().port_timestamp_to_time(ts)
    }
}

#[cfg(test)]
mod tests {
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::*;

    fn nanos(time: Time) -> i128 {
        let nanos: u128 = time.nanos().to_bits() >> 32;
        nanos as i128
    }

    #[test]
    fn now_is_tai() {
        let clock = WindowsClock::CLOCK_TAI;
        let system = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos() as i128;
        let now = nanos(clock.now());

        let expected = system + clock.get_tai_offset() as i128 * 1_000_000_000;
        assert!(
            (now - expected).abs() < 100_000_000,
            "now: {now}, expected: {expected}"
        );
    }

    #[test]
    fn timestamp_conversion_matches_now() {
        let clock = WindowsClock::CLOCK_TAI;

        for _ in 0..100 {
            let timestamp = Timestamp {
                counter: counter_now(),
            };
            let now = nanos(clock.now());
            let converted = nanos(clock.timestamp_to_time(timestamp));
            // Should be the same up to scheduling noise
            assert!(
                (now - converted).abs() < 10_000_000,
                "now: {now}, converted: {converted}"
            );
        }
    }

    #[test]
    fn timestamp_conversion_handles_old_timestamps() {
        let clock = WindowsClock::CLOCK_TAI;

        let counter = counter_now();
        let first = nanos(clock.timestamp_to_time(Timestamp { counter }));
        std::thread::sleep(std::time::Duration::from_millis(200));
        let second = nanos(clock.timestamp_to_time(Timestamp { counter }));

        // A fixed counter value must keep mapping to the same time. The system
        // clock may be steered a little compared to the counter in the meantime.
        assert!(
            (first - second).abs() < 200_000,
            "first: {first}, second: {second}"
        );
    }

    /// Tests the actual steering of the system clock. This needs to run
    /// elevated, and (very briefly) disturbs the system clock:
    ///
    /// `cargo test -- --ignored --test-threads 1`
    #[test]
    #[ignore = "requires administrator rights and changes the system clock"]
    fn steering_system_clock() {
        // Hand the clock back to windows when done, also when the test fails
        struct Restore;
        impl Drop for Restore {
            fn drop(&mut self) {
                WindowsClock::CLOCK_TAI.reset_frequency().unwrap();
            }
        }

        WindowsClock::enable_adjustment_privilege().unwrap();
        let _restore = Restore;
        let mut clock = WindowsClock::CLOCK_TAI;

        // Returns how far the system clock is ahead of the performance counter in
        // nanoseconds, compared to some arbitrary starting point.
        let offset = || {
            let (counter, utc) = counter_and_utc();
            utc as i128 * 100 - counter as i128 * 1_000_000_000 / counter_frequency() as i128
        };

        // Start from a known state
        clock.set_frequency(0.0).unwrap();

        // Stepping forwards and backwards
        for step in [20_000_000i64, -20_000_000, 1_500, -1_500] {
            let before = offset();
            clock.step_clock(Duration::from_nanos(step)).unwrap();
            let after = offset();
            let error = (after - before) - step as i128;
            println!("step of {step}ns: error {error}ns");
            assert!(error.abs() < 25_000, "step {step}: error {error}ns");
        }

        // Frequency changes
        for ppm in [200.0, -200.0, 12.3, 0.0] {
            clock.set_frequency(ppm).unwrap();
            // The new frequency takes effect on the next clock tick
            std::thread::sleep(std::time::Duration::from_millis(100));
            let before = offset();
            let start = counter_now();
            std::thread::sleep(std::time::Duration::from_secs(2));
            let after = offset();
            let elapsed = (counter_now() - start) as f64 / counter_frequency() as f64;
            let measured = (after - before) as f64 / elapsed / 1e3;
            println!("frequency of {ppm}ppm: measured {measured}ppm");
            assert!(
                (measured - ppm).abs() < 5.0,
                "requested {ppm}ppm, measured {measured}ppm"
            );
        }
    }
}
