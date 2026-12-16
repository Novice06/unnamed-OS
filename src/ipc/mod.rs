pub mod pipe;

pub enum IpcError {
    BrokenPipe,
    OperationInterrupted,
}