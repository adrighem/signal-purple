// SPDX-License-Identifier: AGPL-3.0-only
use presage::Manager;
use presage::libsignal_service::content::ContentBody;
use presage::libsignal_service::protocol::{Aci, ServiceId, SessionStore};
use presage::libsignal_service::push_service::DEFAULT_DEVICE_ID;
use presage::libsignal_service::sender::AttachmentSpec;
use presage::libsignal_service::session_store::SessionStoreExt;
use presage::manager::{LeaveGroupOutcome, Registered};
use presage::proto::{AttachmentPointer, Preview};
use presage::store::Store;
use presage_store_sqlite::SqliteStore;

/// The subset of `presage::Manager` operations this crate's command/content
/// handling drives. Generic code depends on this trait instead of the concrete
/// `Manager<SqliteStore, Registered>` so it can be exercised in tests against a
/// fake implementation, without a live Signal connection.
///
/// Every method already converts its underlying `presage`/store error to a
/// `String`: every call site converted it immediately anyway, so doing it once
/// here removes a repeated `.map_err(|error| error.to_string())` at each call.
pub(crate) trait SignalProtocol: Clone {
    fn local_aci(&self) -> Aci;

    async fn send_message(
        &mut self,
        recipient: ServiceId,
        message: ContentBody,
        timestamp: u64,
    ) -> Result<(), String>;

    async fn send_message_to_group(
        &mut self,
        group_key: &[u8; 32],
        message: ContentBody,
        timestamp: u64,
    ) -> Result<(), String>;

    async fn upload_attachment(
        &self,
        spec: AttachmentSpec,
        contents: Vec<u8>,
    ) -> Result<AttachmentPointer, String>;

    async fn get_attachment(&self, pointer: &AttachmentPointer) -> Result<Vec<u8>, String>;

    /// Fetches a preview of the first link in `body` and uploads its image.
    async fn link_preview(&self, body: &str) -> Result<Option<Preview>, String>;

    async fn leave_group(&mut self, master_key: &[u8; 32]) -> Result<LeaveGroupOutcome, String>;

    async fn reset_session(&mut self, recipient: &ServiceId, timestamp: u64) -> Result<(), String>;
}

async fn archive_store_sessions<S>(store: &mut S, recipient: &ServiceId) -> Result<(), String>
where
    S: SessionStore + SessionStoreExt,
{
    let sub_devices = store
        .get_sub_device_sessions(recipient)
        .await
        .map_err(|error| error.to_string())?;

    for device in sub_devices
        .into_iter()
        .chain(std::iter::once(*DEFAULT_DEVICE_ID))
    {
        let address = recipient.to_protocol_address(device);
        if let Some(mut session) = store
            .load_session(&address)
            .await
            .map_err(|error| error.to_string())?
        {
            session
                .archive_current_state()
                .map_err(|error| error.to_string())?;
            store
                .store_session(&address, &session)
                .await
                .map_err(|error| error.to_string())?;
        }
    }

    Ok(())
}

impl SignalProtocol for Manager<SqliteStore, Registered> {
    fn local_aci(&self) -> Aci {
        self.registration_data().service_ids.aci()
    }

    async fn send_message(
        &mut self,
        recipient: ServiceId,
        message: ContentBody,
        timestamp: u64,
    ) -> Result<(), String> {
        Manager::send_message(self, recipient, message, timestamp)
            .await
            .map(drop)
            .map_err(|error| error.to_string())
    }

    async fn send_message_to_group(
        &mut self,
        group_key: &[u8; 32],
        message: ContentBody,
        timestamp: u64,
    ) -> Result<(), String> {
        Manager::send_message_to_group(self, group_key, message, timestamp)
            .await
            .map(drop)
            .map_err(|error| error.to_string())
    }

    async fn upload_attachment(
        &self,
        spec: AttachmentSpec,
        contents: Vec<u8>,
    ) -> Result<AttachmentPointer, String> {
        Manager::upload_attachment(self, spec, contents)
            .await
            .map_err(|error| error.to_string())?
            .map_err(|error| error.to_string())
    }

    async fn get_attachment(&self, pointer: &AttachmentPointer) -> Result<Vec<u8>, String> {
        Manager::get_attachment(self, pointer)
            .await
            .map_err(|error| error.to_string())
    }

    async fn link_preview(&self, body: &str) -> Result<Option<Preview>, String> {
        Manager::link_preview(self, body)
            .await
            .map_err(|error| error.to_string())
    }

    async fn leave_group(&mut self, master_key: &[u8; 32]) -> Result<LeaveGroupOutcome, String> {
        Manager::leave_group(self, master_key)
            .await
            .map_err(|error| error.to_string())
    }

    async fn reset_session(&mut self, recipient: &ServiceId, timestamp: u64) -> Result<(), String> {
        match recipient {
            ServiceId::Aci(_) => Manager::send_session_reset(self, recipient, timestamp)
                .await
                .map_err(|error| error.to_string()),
            ServiceId::Pni(_) => {
                let mut aci_store = self.store().aci_protocol_store();
                archive_store_sessions(&mut aci_store, recipient).await?;
                let mut pni_store = self.store().pni_protocol_store();
                archive_store_sessions(&mut pni_store, recipient).await?;

                let message: ContentBody = presage::proto::NullMessage::default().into();
                Manager::send_message(self, *recipient, message, timestamp)
                    .await
                    .map_err(|error| error.to_string())?;
                Ok(())
            }
        }
    }
}

#[cfg(test)]
pub(crate) mod fake {
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use presage::libsignal_service::protocol::ServiceId;

    use super::*;

    type SentGroupMessage = ([u8; 32], ContentBody, u64);

    #[derive(Clone, Default)]
    pub(crate) struct FakeSignalProtocol {
        pub aci: Option<Aci>,
        pub sent_messages: Arc<Mutex<Vec<(ServiceId, ContentBody, u64)>>>,
        pub sent_group_messages: Arc<Mutex<Vec<SentGroupMessage>>>,
        pub left_groups: Arc<Mutex<Vec<[u8; 32]>>>,
        pub cleared_sessions: Arc<Mutex<Vec<ServiceId>>>,
        /// `None` behaves like a body without a previewable link.
        pub link_preview: Option<Result<Preview, String>>,
        pub link_preview_delay: Option<Duration>,
        pub link_preview_panics: bool,
        pub link_preview_requests: Arc<Mutex<Vec<String>>>,
        /// Result of `get_attachment`; `None` yields an empty download.
        pub attachment_result: Option<Result<Vec<u8>, String>>,
        pub reset_sessions: Arc<Mutex<Vec<(ServiceId, u64)>>>,
    }

    impl SignalProtocol for FakeSignalProtocol {
        fn local_aci(&self) -> Aci {
            self.aci.unwrap_or_else(|| {
                match ServiceId::parse_from_service_id_string(
                    "00000000-0000-4000-8000-000000000001",
                ) {
                    Some(ServiceId::Aci(aci)) => aci,
                    _ => unreachable!(),
                }
            })
        }

        async fn send_message(
            &mut self,
            recipient: ServiceId,
            message: ContentBody,
            timestamp: u64,
        ) -> Result<(), String> {
            self.sent_messages
                .lock()
                .unwrap()
                .push((recipient, message, timestamp));
            Ok(())
        }

        async fn send_message_to_group(
            &mut self,
            group_key: &[u8; 32],
            message: ContentBody,
            timestamp: u64,
        ) -> Result<(), String> {
            self.sent_group_messages
                .lock()
                .unwrap()
                .push((*group_key, message, timestamp));
            Ok(())
        }

        async fn upload_attachment(
            &self,
            _spec: AttachmentSpec,
            _contents: Vec<u8>,
        ) -> Result<AttachmentPointer, String> {
            Ok(AttachmentPointer::default())
        }

        async fn get_attachment(&self, _pointer: &AttachmentPointer) -> Result<Vec<u8>, String> {
            self.attachment_result
                .clone()
                .unwrap_or_else(|| Ok(Vec::new()))
        }

        async fn link_preview(&self, body: &str) -> Result<Option<Preview>, String> {
            self.link_preview_requests
                .lock()
                .unwrap()
                .push(body.to_owned());
            if let Some(delay) = self.link_preview_delay {
                tokio::time::sleep(delay).await;
            }
            assert!(
                !self.link_preview_panics,
                "link preview generation panicked"
            );
            self.link_preview.clone().transpose()
        }

        async fn leave_group(
            &mut self,
            master_key: &[u8; 32],
        ) -> Result<LeaveGroupOutcome, String> {
            self.left_groups.lock().unwrap().push(*master_key);
            Ok(LeaveGroupOutcome {
                peer_notification_sent: true,
                local_group_removed: true,
            })
        }

        async fn reset_session(
            &mut self,
            recipient: &ServiceId,
            timestamp: u64,
        ) -> Result<(), String> {
            self.reset_sessions
                .lock()
                .unwrap()
                .push((*recipient, timestamp));
            self.cleared_sessions.lock().unwrap().push(*recipient);
            Ok(())
        }
    }

    #[tokio::test]
    async fn fake_signal_protocol_records_operations() {
        let mut protocol = FakeSignalProtocol::default();
        let service_id =
            ServiceId::parse_from_service_id_string("00000000-0000-4000-8000-000000000001")
                .unwrap();
        protocol.reset_session(&service_id, 42).await.unwrap();
        assert_eq!(*protocol.cleared_sessions.lock().unwrap(), vec![service_id]);
        assert_eq!(
            *protocol.reset_sessions.lock().unwrap(),
            vec![(service_id, 42)]
        );

        let group_key = [42u8; 32];
        let outcome = protocol.leave_group(&group_key).await.unwrap();
        assert!(outcome.peer_notification_sent);
        assert_eq!(*protocol.left_groups.lock().unwrap(), vec![group_key]);
    }
}
