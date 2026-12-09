use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use dockbridge_core::{is_connection_lost_message, SftpClient, SshSession, TransferManager};
use tokio::sync::Mutex as AsyncMutex;
use tokio::task::JoinHandle;

use crate::callbacks::ConnectionEventHandler;
use crate::errors::DockBridgeError;
use crate::runtime::{block_on, runtime};
use crate::DockBridgeClient;

impl DockBridgeClient {
    pub(super) async fn remove_session_inner(&self, session_id: u64) -> bool {
        if let Some(handle) = self.monitors.lock().await.remove(&session_id) {
            handle.abort();
        }
        self.sessions.lock().await.remove(&session_id).is_some()
    }

    pub(super) async fn remove_session_state_async(&self, session_id: u64) -> bool {
        self.transfer_manager.cancel_session_transfers(session_id);
        self.remove_session_inner(session_id).await
    }

    pub(super) fn notify_session_removed(
        &self,
        session_id: u64,
        removed: bool,
        notify: bool,
        reason: String,
    ) {
        // Removing the session claims the disconnect event, even if aborting
        // a monitor that is already running its cleanup is too late.
        if removed && notify {
            self.connection_event_handler
                .on_session_disconnected(session_id, reason);
        }
    }

    pub(super) fn remove_session(
        &self,
        session_id: u64,
        notify: bool,
        reason: String,
    ) -> Result<(), DockBridgeError> {
        let removed = block_on(self.remove_session_state_async(session_id))?;
        self.notify_session_removed(session_id, removed, notify, reason);
        Ok(())
    }

    pub(super) async fn remove_session_async(&self, session_id: u64, notify: bool, reason: String) {
        let removed = self.remove_session_state_async(session_id).await;
        self.notify_session_removed(session_id, removed, notify, reason);
    }

    pub(super) fn connection_lost_message(result: &DockBridgeError) -> Option<&str> {
        match result {
            DockBridgeError::Other { message } | DockBridgeError::ConnectionLost { message }
                if is_connection_lost_message(message) =>
            {
                Some(message)
            }
            _ => None,
        }
    }

    pub(super) fn handle_session_result<T>(
        &self,
        session_id: u64,
        result: Result<T, DockBridgeError>,
    ) -> Result<T, DockBridgeError> {
        if let Err(error) = &result {
            if let Some(message) = Self::connection_lost_message(error) {
                if let Err(error) = self.remove_session(session_id, true, message.to_string()) {
                    eprintln!("failed to remove disconnected session {session_id}: {error}");
                }
            }
        }
        result
    }

    pub(super) async fn handle_session_result_async<T>(
        &self,
        session_id: u64,
        result: Result<T, DockBridgeError>,
    ) -> Result<T, DockBridgeError> {
        if let Err(error) = &result {
            if let Some(message) = Self::connection_lost_message(error) {
                self.remove_session_async(session_id, true, message.to_string())
                    .await;
            }
        }
        result
    }

    pub(super) fn spawn_health_monitor(&self, session_id: u64) -> Result<(), DockBridgeError> {
        let _ = block_on(self.spawn_health_monitor_inner(session_id))?;
        Ok(())
    }

    pub(super) async fn spawn_health_monitor_inner(
        &self,
        session_id: u64,
    ) -> Result<(), DockBridgeError> {
        let interval_secs = self.config.session_health_check_interval_secs.max(1);
        let sessions = Arc::clone(&self.sessions);
        let monitors = Arc::clone(&self.monitors);
        let monitors_in_task = Arc::clone(&monitors);
        let transfer_manager = Arc::clone(&self.transfer_manager);
        let connection_event_handler = Arc::clone(&self.connection_event_handler);

        let monitor_task = runtime()?.spawn(async move {
            let interval = Duration::from_secs(interval_secs);

            loop {
                tokio::time::sleep(interval).await;

                let session = {
                    let sessions = sessions.lock().await;
                    sessions.get(&session_id).cloned()
                };
                let Some(session) = session else {
                    return;
                };

                let check_result = SftpClient::new(session.as_ref()).check_alive().await;

                if let Err(error) = check_result {
                    let message = error.to_string();
                    if is_connection_lost_message(&message) {
                        finish_disconnected_monitor(
                            session_id,
                            message,
                            &sessions,
                            &monitors_in_task,
                            &transfer_manager,
                            connection_event_handler.as_ref(),
                        )
                        .await;
                        break;
                    }
                }
            }
        });

        monitors.lock().await.insert(session_id, monitor_task);
        Ok(())
    }
}

pub(super) async fn finish_disconnected_monitor(
    session_id: u64,
    reason: String,
    sessions: &AsyncMutex<HashMap<u64, Arc<SshSession>>>,
    monitors: &AsyncMutex<HashMap<u64, JoinHandle<()>>>,
    transfer_manager: &TransferManager,
    connection_event_handler: &dyn ConnectionEventHandler,
) {
    transfer_manager.cancel_session_transfers(session_id);
    monitors.lock().await.remove(&session_id);
    let removed = sessions.lock().await.remove(&session_id).is_some();
    // No await between claiming the event and notifying: another removal
    // must neither duplicate the event nor abort its owner before delivery.
    if removed {
        connection_event_handler.on_session_disconnected(session_id, reason);
    }
}
