use std::sync::OnceLock;

use crate::errors::DockBridgeError;

static RUNTIME: OnceLock<Result<tokio::runtime::Runtime, DockBridgeError>> = OnceLock::new();

pub(super) fn runtime() -> Result<&'static tokio::runtime::Runtime, DockBridgeError> {
    RUNTIME
        .get_or_init(|| {
            tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .map_err(|err| DockBridgeError::Other {
                    message: format!("failed to create Tokio runtime: {err}"),
                })
        })
        .as_ref()
        .map_err(Clone::clone)
}
