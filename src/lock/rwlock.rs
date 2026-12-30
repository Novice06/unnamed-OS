use core::{cell::UnsafeCell, ops::{Deref, DerefMut}};

use alloc::{collections::VecDeque, sync::Arc};

use crate::{lock::{crit_sec::CriticalGuard, spinlock::SpinLockIrqSave}, smp::CpuInfo, task::Thread};

#[derive(Clone, Copy, PartialEq, Eq)]
enum WaitKind {
    Read,
    Write,
}

struct Waiter {
    kind: WaitKind,
    thread: Arc<Thread>,
}

struct RwState {
    readers: usize,
    writer_active: bool,
    waiters: VecDeque<Waiter>,
}

pub struct RwLock<T> {
    state: SpinLockIrqSave<RwState>,
    data: UnsafeCell<T>,
}

unsafe impl<T> Send for RwLock<T> {}
unsafe impl<T> Sync for RwLock<T> {}

impl<T> RwLock<T> {
    pub const fn new(data: T) -> Self {
        Self {
            state: SpinLockIrqSave::new(RwState {
                readers: 0,
                writer_active: false,
                waiters: VecDeque::new(),
            }),
            data: UnsafeCell::new(data),
        }
    }

    pub fn read(&self) -> RwLockReadGuard<'_, T> {
        let mut state = self.state.lock();

        // Fast path : no writer and and empty waiter
        if !state.writer_active && state.waiters.is_empty() {
            state.readers += 1;
            return RwLockReadGuard { lock: self };
        }

        // Slow path : enqueu ourselves and wait for the resource to become available
        let current_thread = CriticalGuard::with(|| CpuInfo::get_current().current_thread.as_ref().unwrap().clone());

        let waiter = Waiter {
            kind: WaitKind::Read,
            thread: current_thread.clone(),
        };

        state.waiters.push_back(waiter);
        current_thread.set_state(crate::task::ThreadState::Sleeping);

        drop(state); // Très important : relâcher le spinlock AVANT de dormir !
        crate::task::scheduler::yield_task();

        RwLockReadGuard { lock: self }
    }

    pub fn read_priority(&self) -> RwLockReadGuard<'_, T> {
        let mut state = self.state.lock();

        // Fast path : no writer
        if !state.writer_active {
            state.readers += 1;
            return RwLockReadGuard { lock: self };
        }

        // Slow path : enqueu ourselves and wait for the resource to become available
        let current_thread = CriticalGuard::with(|| CpuInfo::get_current().current_thread.as_ref().unwrap().clone());

        let waiter = Waiter {
            kind: WaitKind::Read,
            thread: current_thread.clone(),
        };

        state.waiters.push_back(waiter);
        current_thread.set_state(crate::task::ThreadState::Sleeping);

        drop(state); // Très important : relâcher le spinlock AVANT de dormir !
        crate::task::scheduler::yield_task();

        RwLockReadGuard { lock: self }
    }

    pub fn write(&self) -> RwLockWriteGuard<'_, T> {
        let mut state = self.state.lock();

        // Fast path : no one is using the lock and no one is waiting
        if !state.writer_active && state.readers == 0 && state.waiters.is_empty() {
            state.writer_active = true;
            return RwLockWriteGuard { lock: self };
        }

        let current_thread = CriticalGuard::with(|| CpuInfo::get_current().current_thread.as_ref().unwrap().clone());

        let waiter = Waiter {
            kind: WaitKind::Write,
            thread: current_thread.clone(),
        };

        state.waiters.push_back(waiter);
        current_thread.set_state(crate::task::ThreadState::Sleeping);

        drop(state);
        crate::task::scheduler::yield_task();

        RwLockWriteGuard { lock: self }
    }

    pub fn try_write(&self) -> Option<RwLockWriteGuard<'_, T>> {
        let mut state = self.state.lock();

        // Fast path Only !!
        if !state.writer_active && state.readers == 0 && state.waiters.is_empty() {
            state.writer_active = true;
            return Some(RwLockWriteGuard { lock: self });
        }

        None
    }

    fn wake_next(state: &mut RwState) {
        let Some(front) = state.waiters.front() else {
            return;
        };

        match front.kind {
            WaitKind::Write => {
                // only 1 writer can own the lock
                let waiter = state.waiters.pop_front().unwrap();
                state.writer_active = true;
                crate::task::scheduler::wake_thread(waiter.thread.clone());
            }
            WaitKind::Read => {
                // wake all next reader at once !
                while let Some(w) = state.waiters.front() {
                    if w.kind != WaitKind::Read {
                        break;
                    }
                    let waiter = state.waiters.pop_front().unwrap();
                    state.readers += 1;
                    crate::task::scheduler::wake_thread(waiter.thread.clone());
                }
            }
        }
    }
}

pub struct RwLockReadGuard<'a, T> {
    lock: &'a RwLock<T>,
}

impl<T> Deref for RwLockReadGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &Self::Target {
        unsafe { &*self.lock.data.get() }
    }
}

impl<T> Drop for RwLockReadGuard<'_, T> {
    fn drop(&mut self) {
        let mut state = self.lock.state.lock();
        state.readers -= 1;
        if state.readers == 0 {
            RwLock::<T>::wake_next(&mut state);
        }
    }
}

pub struct RwLockWriteGuard<'a, T> {
    lock: &'a RwLock<T>,
}

impl<T> Deref for RwLockWriteGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &Self::Target {
        unsafe { &*self.lock.data.get() }
    }
}

impl<T> DerefMut for RwLockWriteGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        unsafe { &mut *self.lock.data.get() }
    }
}

impl<T> Drop for RwLockWriteGuard<'_, T> {
    fn drop(&mut self) {
        let mut state = self.lock.state.lock();
        state.writer_active = false;
        RwLock::<T>::wake_next(&mut state);
    }
}