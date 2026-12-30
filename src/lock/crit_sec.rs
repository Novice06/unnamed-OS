use crate::{disable_interrupts, enable_interrupts, get_rflags};

pub struct CriticalGuard {
    was_enabled: bool,  // interrupt state
}

impl CriticalGuard {
    pub fn enter_critical_section() -> Self {
        let was_enabled = unsafe {
            let rflags = get_rflags();

            disable_interrupts();

            (rflags & (1 << 9)) != 0
        };

        Self { was_enabled }
    }

    pub fn with<F, T>(critical: F) -> T 
    where
        F: FnOnce() -> T
    {
        let _guard = Self::enter_critical_section();
        critical()
    }
}

impl Drop for CriticalGuard {
    fn drop(&mut self) {
        if self.was_enabled {
            unsafe { enable_interrupts() };
        }
    }
}

pub struct NonCriticalGuard {
    were_enabled: bool,
}

impl NonCriticalGuard {
    pub fn enter() -> Self {
        let were_enabled = unsafe {
            let rflags = get_rflags();

            enable_interrupts();

            (rflags & (1 << 9)) != 0
        };

        Self { were_enabled }
    }

    pub fn with<F, T>(critical: F) -> T
    where
        F: FnOnce() -> T,
    {
        let _guard = Self::enter();
        critical()
    }
}

impl Drop for NonCriticalGuard {
    fn drop(&mut self) {
        if !self.were_enabled {
            unsafe { disable_interrupts() };
        }
    }
}