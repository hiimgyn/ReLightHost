use std::panic;
use std::sync::Arc;
use parking_lot::Mutex;
use std::time::{Duration, Instant};
use serde::{Deserialize, Serialize};

/// Plugin status tracking
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", content = "data")]
pub enum PluginStatus {
    Ok,
    Crashed(String),
    Timeout(Duration),
    Error(String),
}

/// Crash protection state
#[derive(Debug, Clone, Serialize)]
pub struct CrashProtection {
    pub status: PluginStatus,
    pub crash_count: usize,
    #[serde(skip)]
    pub last_crash_time: Option<Instant>,
    /// A native fault (access violation, …) was caught inside the plugin.
    /// Its state is undefined: never recovered, never reset, never called again.
    pub native_fault: bool,
}

impl CrashProtection {
    pub fn new() -> Self {
        Self {
            status: PluginStatus::Ok,
            crash_count: 0,
            last_crash_time: None,
            native_fault: false,
        }
    }

    pub fn mark_crashed(&mut self, reason: String) {
        log::error!("💥 Plugin crashed: {}", reason);
        self.status = PluginStatus::Crashed(reason);
        self.crash_count += 1;
        self.last_crash_time = Some(Instant::now());
    }

    /// A fault caught by [`guard_native`]: stays crashed for good.
    pub fn mark_native_fault(&mut self, code: u32) {
        self.native_fault = true;
        self.mark_crashed(format!("native fault {code:#010X} inside the plugin; it stays bypassed, remove it and add it again"));
    }

    pub fn reset(&mut self) {
        if self.native_fault {
            return;
        }
        log::info!("✅ Plugin status reset");
        self.status = PluginStatus::Ok;
        // Keep crash_count for statistics
    }

    pub fn is_healthy(&self) -> bool {
        matches!(self.status, PluginStatus::Ok)
    }

    /// Attempt automatic recovery after a crash with cooldown/rate limiting.
    /// Returns true when recovery succeeded and processing may resume.
    pub fn try_auto_recover(&mut self) -> bool {
        // A configuration error (e.g. unsupported sample rate) is not a
        // transient crash — nothing to recover from until the plugin is
        // re-created under a working configuration.
        if matches!(self.status, PluginStatus::Error(_)) || self.native_fault {
            return false;
        }
        // Do not enter an infinite crash loop for unstable plugins.
        if !self.should_auto_restart() {
            return false;
        }

        // Give plugin internals time to settle before re-enabling processing.
        const RECOVERY_COOLDOWN: Duration = Duration::from_secs(2);
        if let Some(last_crash) = self.last_crash_time {
            if last_crash.elapsed() < RECOVERY_COOLDOWN {
                return false;
            }
        }

        if !self.is_healthy() {
            log::warn!("Attempting automatic plugin recovery after crash");
            self.status = PluginStatus::Ok;
            return true;
        }

        true
    }

    #[allow(dead_code)]
    pub fn should_auto_restart(&self) -> bool {
        // Auto-restart if crashed less than 3 times
        self.crash_count < 3
    }
}

impl Default for CrashProtection {
    fn default() -> Self {
        Self::new()
    }
}

/// Wrap unsafe plugin operations with panic catching
pub fn protected_call<F, R>(f: F) -> Result<R, String>
where
    F: FnOnce() -> R + panic::UnwindSafe,
{
    match panic::catch_unwind(f) {
        Ok(result) => Ok(result),
        Err(panic_info) => {
            let msg = if let Some(s) = panic_info.downcast_ref::<&str>() {
                s.to_string()
            } else if let Some(s) = panic_info.downcast_ref::<String>() {
                s.clone()
            } else {
                "Unknown panic".to_string()
            };
            Err(format!("Plugin panicked: {}", msg))
        }
    }
}

/// Runs `f` under a Windows SEH guard and returns the exception code of an
/// access-violation-class fault raised inside it (see seh_guard.c for the
/// list; breakpoints and stack overflow are not caught). `catch_unwind`
/// above only sees Rust panics — a plugin DLL dereferencing a bad pointer
/// is a structured exception, not a panic.
///
/// Costs no allocation and no per-call setup (x64 SEH is table-based).
/// After an `Err` the plugin's state is undefined: never call it again.
/// `f` must not panic and should hold nothing that needs dropping — the
/// fault unwinds straight through it.
#[cfg(all(windows, target_env = "msvc"))]
pub fn guard_native<F: FnMut()>(f: &mut F) -> Result<(), u32> {
    use std::ffi::c_void;
    extern "C" {
        fn relight_seh_call(f: unsafe extern "C" fn(*mut c_void), ctx: *mut c_void) -> u32;
    }
    unsafe extern "C" fn call<F: FnMut()>(ctx: *mut c_void) {
        (*(ctx as *mut F))()
    }
    match unsafe { relight_seh_call(call::<F>, f as *mut F as *mut c_void) } {
        0 => Ok(()),
        code => Err(code),
    }
}

/// No SEH off MSVC: the call runs unguarded.
#[cfg(not(all(windows, target_env = "msvc")))]
pub fn guard_native<F: FnMut()>(f: &mut F) -> Result<(), u32> {
    f();
    Ok(())
}

/// Shared crash protection state
pub type SharedCrashProtection = Arc<Mutex<CrashProtection>>;

/// Create a new shared crash protection instance
pub fn create_shared() -> SharedCrashProtection {
    Arc::new(Mutex::new(CrashProtection::new()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_crash_protection_lifecycle() {
        let mut protection = CrashProtection::new();
        assert!(protection.is_healthy());
        assert_eq!(protection.crash_count, 0);

        protection.mark_crashed("Test crash".to_string());
        assert!(!protection.is_healthy());
        assert_eq!(protection.crash_count, 1);

        protection.reset();
        assert!(protection.is_healthy());
        assert_eq!(protection.crash_count, 1); // Preserved for statistics
    }

    #[test]
    fn test_protected_call_success() {
        let result = protected_call(|| {
            42
        });
        assert_eq!(result, Ok(42));
    }

    #[test]
    fn test_protected_call_panic() {
        let result = protected_call(|| {
            panic!("Test panic");
        });
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("Test panic"));
    }

    #[test]
    fn test_auto_restart_threshold() {
        let mut protection = CrashProtection::new();
        
        protection.mark_crashed("Crash 1".to_string());
        assert!(protection.should_auto_restart());
        
        protection.mark_crashed("Crash 2".to_string());
        assert!(protection.should_auto_restart());
        
        protection.mark_crashed("Crash 3".to_string());
        assert!(!protection.should_auto_restart()); // Too many crashes
    }

    #[test]
    fn test_auto_recover_after_cooldown() {
        let mut protection = CrashProtection::new();
        protection.mark_crashed("Crash".to_string());

        // Immediate recovery should be blocked by cooldown.
        assert!(!protection.try_auto_recover());

        // Simulate cooldown elapsed.
        protection.last_crash_time = Some(Instant::now() - Duration::from_secs(3));
        assert!(protection.try_auto_recover());
        assert!(protection.is_healthy());
    }

    #[cfg(all(windows, target_env = "msvc"))]
    #[test]
    fn native_fault_inside_the_guard_is_an_error_not_a_dead_process() {
        let mut ran = 0;
        assert_eq!(guard_native(&mut || ran += 1), Ok(()));
        assert_eq!(ran, 1);
        // black_box: a write through a literal null is UB the compiler may fold away.
        let bad = std::hint::black_box(8usize) as *mut u32;
        let r = guard_native(&mut || unsafe { std::ptr::write_volatile(bad, 1) });
        assert_eq!(r, Err(0xC000_0005), "EXCEPTION_ACCESS_VIOLATION");
        assert_eq!(guard_native(&mut || ran += 1), Ok(()), "guard usable again");
    }

    #[test]
    fn a_native_fault_is_never_recovered_or_reset() {
        let mut p = CrashProtection::new();
        p.mark_native_fault(0xC000_0005);
        p.last_crash_time = Some(Instant::now() - Duration::from_secs(60));
        assert!(!p.try_auto_recover());
        p.reset();
        assert!(matches!(p.status, PluginStatus::Crashed(_)));
    }

    #[test]
    fn auto_recover_does_not_clear_a_configuration_error() {
        let mut p = CrashProtection::new();
        p.status = PluginStatus::Error("requires 48 kHz".into());
        assert!(!p.try_auto_recover());
        assert!(matches!(p.status, PluginStatus::Error(_)));
    }
}
