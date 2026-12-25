use alloc::{collections::VecDeque, sync::Arc};

use crate::{ipc::IpcError, lock::{crit_sec::CriticalGuard, mutex::Mutex}, task::{self, scheduler}, vfs::{self, VfsError, Vnode}};

struct Pipe {
    buffer: VecDeque<u8>,

    reader_is_open: bool,
    writer_is_open: bool,
}

struct PipeConnector {
    pipe: Mutex<Pipe>,
    waiting_readers: scheduler::InterruptibleQueue,
    waiting_writers: scheduler::InterruptibleQueue,
}

impl PipeConnector {
    const MAX_PIPE_SIZE: usize = 8 * 0x1000;
    const PIPE_BUF: usize = 0x1000;
    fn new() -> Self{
        Self { 
            pipe: Mutex::new(
                Pipe {
                    buffer: VecDeque::with_capacity(Self::MAX_PIPE_SIZE),
                    reader_is_open: true,
                    writer_is_open: true,
                }
            ),
            waiting_readers: scheduler::InterruptibleQueue::new(),
            waiting_writers: scheduler::InterruptibleQueue::new(),
        }
    }

    fn read(&self, buffer: &mut [u8]) -> Result<usize, IpcError> {
        if buffer.is_empty() { return Ok(0); }

        loop {
            let mut pipe = self.pipe.lock();
            let len = buffer.len().min(pipe.buffer.len());

            if len > 0 {
                let (first, second) = pipe.buffer.as_slices();

                if first.len() >= len {
                    buffer[..len].copy_from_slice(&first[..len]);
                } else {
                    let first_len = first.len();

                    buffer[..first_len].copy_from_slice(first);
                    buffer[first_len..len].copy_from_slice(&second[..len - first_len]);
                }

                pipe.buffer.drain(..len);
            }
            else if pipe.writer_is_open {
                CriticalGuard::with(move || {
                    self.waiting_readers.prepare_to_wait();
                    drop(pipe);
                });

                if self.waiting_readers.wait().is_err() {
                    return Err(IpcError::OperationInterrupted);
                }
                continue;
            }
            
            self.waiting_writers.wake_all();
            return Ok(len);
        }
    }

    fn write(&self, buffer: &[u8]) -> Result<usize, IpcError> {
        if buffer.is_empty() { return Ok(0); }

        loop {
            let mut pipe = self.pipe.lock();

            if !pipe.reader_is_open {
                task::signal::raise_signal(task::signal::SIGPIPE); // sigpipe
                return Err(IpcError::BrokenPipe);
            }

            let len = buffer.len().min(Self::MAX_PIPE_SIZE - pipe.buffer.len());
            let minimum = buffer.len().min(Self::PIPE_BUF);

            if len >= minimum {
                pipe.buffer.extend(buffer[..len].iter());

                self.waiting_readers.wake_all();
                return Ok(len);
            }

            CriticalGuard::with(move || {
                self.waiting_writers.prepare_to_wait();
                drop(pipe);
            });

            if self.waiting_writers.wait().is_err() {
                return Err(IpcError::OperationInterrupted);
            }
        }
    }
}

pub struct PipeReader {
    connector: Arc<PipeConnector>,
}

impl Drop for PipeReader {
    fn drop(&mut self) {
        let mut pipe = self.connector.pipe.lock();
        pipe.reader_is_open = false;

        self.connector.waiting_writers.wake_all();
    }
}

impl Vnode for PipeReader {
    fn read(&self, _offset: u64, buffer: &mut [u8]) -> Result<usize, crate::vfs::VfsError> {
        self.connector.read(buffer).map_err(|e| {
            match e {
                IpcError::BrokenPipe => VfsError::BrokenPipe,
                IpcError::OperationInterrupted => VfsError::OperationInterrupted,
            }
        })
    }

    fn write(&self, _offset: u64, _buffer: &[u8]) -> Result<usize, crate::vfs::VfsError> {
        Err(VfsError::NotSupported)
    }

    fn append(&self, _buffer: &[u8]) -> Result<u64, VfsError> {
        Err(VfsError::NotSupported)
    }

    fn vtype(&self) -> crate::vfs::VnodeType {
        vfs::VnodeType::VPIPE
    }

    fn create(&self, _name: &str, _vtype: vfs::VnodeType, _mode: u32) -> Result<Arc<dyn Vnode>, VfsError> {
        Err(VfsError::NotSupported)
    }

    fn lookup(&self, _name: &str) -> Result<Arc<dyn Vnode>, VfsError> {
        Err(VfsError::NotSupported)
    }

    fn trunc(&self) -> Result<(), VfsError> {
        Err(VfsError::NotSupported)
    }
}

pub struct PipeWriter {
    connector: Arc<PipeConnector>
}

impl Drop for PipeWriter {
    fn drop(&mut self) {
        let mut pipe = self.connector.pipe.lock();
        pipe.writer_is_open = false;

        self.connector.waiting_readers.wake_all();
    }
}

impl Vnode for PipeWriter {
    fn read(&self, _offset: u64, _buffer: &mut [u8]) -> Result<usize, crate::vfs::VfsError> {
        Err(VfsError::NotSupported)
    }

    fn write(&self, _offset: u64, buffer: &[u8]) -> Result<usize, crate::vfs::VfsError> {
        self.connector.write(buffer).map_err(|e| {
            match e {
                IpcError::BrokenPipe => VfsError::BrokenPipe,
                IpcError::OperationInterrupted => VfsError::OperationInterrupted,
            }
        })
    }

    fn append(&self, _buffer: &[u8]) -> Result<u64, VfsError> {
        Err(VfsError::NotSupported)
    }

    fn vtype(&self) -> crate::vfs::VnodeType {
        vfs::VnodeType::VPIPE
    }

    fn create(&self, _name: &str, _vtype: vfs::VnodeType, _mode: u32) -> Result<Arc<dyn Vnode>, VfsError> {
        Err(VfsError::NotSupported)
    }

    fn lookup(&self, _name: &str) -> Result<Arc<dyn Vnode>, VfsError> {
        Err(VfsError::NotSupported)
    }

    fn trunc(&self) -> Result<(), VfsError> {
        Err(VfsError::NotSupported)
    }
}

pub fn create() -> (PipeReader, PipeWriter) {
    let connector = Arc::new(PipeConnector::new());

    let reader = PipeReader {
        connector: connector.clone()
    };

    let writer = PipeWriter {
        connector
    };

    (reader, writer)
}