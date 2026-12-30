//! # High-Resolution Multimedia Timer for Windows
//!
//! Переключает системный таймер прерываний Windows с 15.625 мс (64 Гц)
//! на 1.0 мс (1000 Гц), устраняя микростаттеры и задержки в `sleep`, `WaitUntil`
//! и микросекундном пейсинге сетевых пакетов.

#[cfg(windows)]
mod power_throttling {
    use parking_lot::Mutex;

    const PROCESS_POWER_THROTTLING: u32 = 4;
    const PROCESS_POWER_THROTTLING_CURRENT_VERSION: u32 = 1;
    const PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION: u32 = 0x4;

    #[repr(C)]
    struct ProcessPowerThrottlingState {
        version: u32,
        control_mask: u32,
        state_mask: u32,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GetCurrentProcess() -> *mut core::ffi::c_void;
        fn SetProcessInformation(
            h_process: *mut core::ffi::c_void,
            process_information_class: u32,
            process_information: *const core::ffi::c_void,
            process_information_size: u32,
        ) -> i32;
    }

    fn set_timer_throttling_disabled(disabled: bool) -> Result<(), std::io::Error> {
        let state = ProcessPowerThrottlingState {
            version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
            control_mask: if disabled {
                PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION
            } else {
                0
            },
            state_mask: 0,
        };
        // SAFETY: `GetCurrentProcess` returns the pseudo-handle for the calling process.
        // `state` is a properly initialized `#[repr(C)]` `PROCESS_POWER_THROTTLING_STATE`
        // buffer valid for the duration of `SetProcessInformation`.
        let ok = unsafe {
            SetProcessInformation(
                GetCurrentProcess(),
                PROCESS_POWER_THROTTLING,
                (&raw const state).cast::<core::ffi::c_void>(),
                core::mem::size_of::<ProcessPowerThrottlingState>() as u32,
            )
        };
        if ok != 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error())
        }
    }

    #[derive(Default)]
    pub(super) struct RefState {
        refs: usize,
        engaged: bool,
    }

    impl RefState {
        pub(super) fn acquire<F>(&mut self, apply: F) -> bool
        where
            F: FnOnce(bool) -> bool,
        {
            if self.refs == 0 {
                if !apply(true) {
                    return false;
                }
                self.engaged = true;
            }
            self.refs += 1;
            true
        }

        pub(super) fn release<F>(&mut self, apply: F)
        where
            F: FnOnce(bool),
        {
            if self.refs == 0 {
                return;
            }
            self.refs -= 1;
            if self.refs == 0 && self.engaged {
                self.engaged = false;
                apply(false);
            }
        }
    }

    static STATE: Mutex<RefState> = Mutex::new(RefState {
        refs: 0,
        engaged: false,
    });

    pub(super) fn acquire() -> bool {
        STATE.lock().acquire(|disabled| {
            match set_timer_throttling_disabled(disabled) {
                Ok(()) => {
                    tracing::debug!("Process timer resolution throttling disabled for active session");
                    true
                }
                Err(err) => {
                    tracing::debug!(
                        "SetProcessInformation(ProcessPowerThrottling) unavailable or rejected: {:?}",
                        err
                    );
                    false
                }
            }
        })
    }

    pub(super) fn release() {
        STATE.lock().release(|disabled| {
            if let Err(err) = set_timer_throttling_disabled(disabled) {
                tracing::debug!(
                    "Failed to restore ProcessPowerThrottling default state: {:?}",
                    err
                );
            } else {
                tracing::debug!("Process timer resolution throttling restored to OS default");
            }
        });
    }
}

#[cfg(windows)]
pub struct ScopedTimerPeriod {
    period_ms: u32,
    active: bool,
    throttling_guard: bool,
}

#[cfg(windows)]
impl ScopedTimerPeriod {
    /// Установить системное разрешение таймера в миллисекундах (обычно 1 мс).
    /// На время жизни guard также отключает игнорирование разрешения таймера
    /// в энергосбережении процесса Windows 11 (с подсчётом ссылок для вложенных вызовов).
    /// При выходе из области видимости (Drop) автоматически восстанавливает системное значение.
    pub fn set(period_ms: u32) -> Self {
        #[link(name = "winmm")]
        extern "system" {
            fn timeBeginPeriod(u_period: u32) -> u32;
        }
        // SAFETY: timeBeginPeriod принимает целочисленный период в мс и потокобезопасен в WinMM.
        let res = unsafe { timeBeginPeriod(period_ms) };
        let active = res == 0;
        if active {
            tracing::debug!("Windows Multimedia Timer установлен на {} мс", period_ms);
        } else {
            tracing::warn!(
                "Не удалось вызвать timeBeginPeriod({}): код {}",
                period_ms,
                res
            );
        }
        let throttling_guard = active && power_throttling::acquire();
        Self {
            period_ms,
            active,
            throttling_guard,
        }
    }
}

#[cfg(windows)]
impl Drop for ScopedTimerPeriod {
    fn drop(&mut self) {
        if self.throttling_guard {
            self.throttling_guard = false;
            power_throttling::release();
        }
        if !self.active {
            return;
        }
        #[link(name = "winmm")]
        extern "system" {
            fn timeEndPeriod(u_period: u32) -> u32;
        }
        // SAFETY: Парный вызов timeEndPeriod с тем же period_ms, для которого timeBeginPeriod вернул TIMERR_NOERROR (0).
        unsafe {
            let res = timeEndPeriod(self.period_ms);
            if res == 0 {
                tracing::debug!(
                    "Windows Multimedia Timer успешно сброшен ({})",
                    self.period_ms
                );
            }
        }
    }
}

#[cfg(not(windows))]
pub struct ScopedTimerPeriod;

#[cfg(not(windows))]
impl ScopedTimerPeriod {
    pub fn set(_period_ms: u32) -> Self {
        Self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_scoped_timer_creation() {
        let _outer = ScopedTimerPeriod::set(1);
        let _inner = ScopedTimerPeriod::set(1);
        // Timer и режим таймера процесса автоматически вернутся в исходное состояние при drop
    }

    #[cfg(windows)]
    #[test]
    fn test_power_throttling_refcount_restores_only_on_last_release() {
        let mut state = power_throttling::RefState::default();
        let mut calls = Vec::new();

        assert!(state.acquire(|disabled| {
            calls.push(disabled);
            true
        }));
        assert!(state.acquire(|disabled| {
            calls.push(disabled);
            true
        }));
        assert_eq!(calls, vec![true]);

        state.release(|disabled| calls.push(disabled));
        assert_eq!(calls, vec![true]);

        state.release(|disabled| calls.push(disabled));
        assert_eq!(calls, vec![true, false]);

        // Extra release is a no-op
        state.release(|disabled| calls.push(disabled));
        assert_eq!(calls, vec![true, false]);
    }

    #[cfg(windows)]
    #[test]
    fn test_power_throttling_failed_acquire_does_not_restore() {
        let mut state = power_throttling::RefState::default();
        let mut calls = Vec::new();

        assert!(!state.acquire(|disabled| {
            calls.push(disabled);
            false
        }));
        state.release(|disabled| calls.push(disabled));
        assert_eq!(calls, vec![true]);
    }
}
