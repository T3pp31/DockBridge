pub mod manager;

#[deprecated(note = "use crate::transfer_overwrite")]
pub mod overwrite {
    pub use crate::transfer_overwrite::*;
}

#[deprecated(note = "use crate::transfer_overwrite::TransferOverwritePolicy")]
pub use crate::transfer_overwrite::TransferOverwritePolicy;

pub use manager::{
    BatchResult, TransferDirection, TransferEndpoint, TransferManager, TransferStatus, TransferTask,
};
