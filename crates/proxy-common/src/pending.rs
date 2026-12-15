use serde_json::Value;
use std::{
    collections::{HashMap, HashSet},
    sync::Mutex,
};

use tokio::sync::oneshot;

#[derive(Default)]
pub struct PendingResponses {
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    pending: HashMap<Value, oneshot::Sender<Value>>,
    owned: HashSet<Value>,
}

impl PendingResponses {
    pub fn new() -> Self {
        Self::default()
    }

    /// Includes dispatched requests whose caller has already timed out.
    pub fn has_owned_ids(&self) -> bool {
        !self.state.lock().unwrap().owned.is_empty()
    }

    pub async fn request(
        &self,
        writer: &crate::FrameWriter,
        id: Value,
        method: &str,
        params: Value,
        timeout: std::time::Duration,
    ) -> std::io::Result<Value> {
        use std::io::{Error, ErrorKind};
        let mut response = self.register(id.clone());
        let frame = crate::encode_lsp(&serde_json::json!({
            "jsonrpc": "2.0", "id": id, "method": method, "params": params
        }));
        let (start_write, mut started) = oneshot::channel();
        let exchange = async {
            let reply = tokio::select! {
                result = &mut response => result,
                written = writer.write_frame(frame.into_bytes(), Some(start_write)) => {
                    written?;
                    response.await
                }
            };
            reply.map_err(|_| Error::new(ErrorKind::Interrupted, "request canceled"))
        };
        let error = match tokio::time::timeout(timeout, exchange).await {
            Ok(Ok(response)) => return Ok(response),
            Ok(Err(error)) => error,
            Err(_) => ErrorKind::TimedOut.into(),
        };
        started.close();
        let dispatched = started.try_recv().is_ok();
        {
            let mut state = self.state.lock().unwrap();
            state.pending.remove(&id);
            if !dispatched {
                state.owned.remove(&id);
            }
        }
        if dispatched && matches!(error.kind(), ErrorKind::TimedOut | ErrorKind::Interrupted) {
            writer.cancel(&id);
        }
        Err(error)
    }

    pub fn register(&self, id: Value) -> oneshot::Receiver<Value> {
        let (sender, receiver) = oneshot::channel();
        let mut state = self.state.lock().unwrap();
        state.owned.insert(id.clone());
        state.pending.insert(id, sender);
        receiver
    }

    /// Dropping the reply sender wakes the request so it can withdraw or cancel its frame.
    pub fn cancel(&self, id: &Value) {
        let mut state = self.state.lock().unwrap();
        state.pending.remove(id);
    }

    /// Returns true when the response belongs to the proxy and must not be
    /// forwarded to the editor, including responses that arrive after timeout.
    pub fn route(&self, message: &Value) -> bool {
        if message.get("method").is_some() {
            return false;
        }
        let Some(id) = message.get("id") else {
            return false;
        };

        let (sender, owned) = {
            let mut state = self.state.lock().unwrap();
            let sender = state.pending.remove(id);
            let owned = state.owned.remove(id);
            (sender, owned)
        };
        if let Some(sender) = sender {
            let _ = sender.send(message.clone());
            return true;
        }

        owned
    }

    pub fn clear(&self) {
        let mut state = self.state.lock().unwrap();
        state.pending.clear();
        state.owned.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::{io::ErrorKind, time::Duration};
    use tokio::io::{duplex, AsyncReadExt};

    async fn assert_unsent_timeout_releases_id(fill_queue: bool) {
        let (sink, mut reader) = duplex(1);
        let (writer, task) = crate::FrameWriter::start(sink);
        writer.send_raw(b"busy".to_vec()).await.unwrap();
        assert_eq!(reader.read_u8().await.unwrap(), b'b');
        let filler = json!({ "jsonrpc": "2.0", "method": "test/notification" });
        let mut expected = b"usy".to_vec();
        if fill_queue {
            while writer.try_notify(&filler) {
                expected.extend(crate::encode_lsp(&filler).bytes());
            }
        }

        let pending = PendingResponses::new();
        let id = json!("unsent");
        let error = pending
            .request(
                &writer,
                id.clone(),
                "test/request",
                Value::Null,
                Duration::from_secs(1),
            )
            .await
            .unwrap_err();
        assert_eq!(error.kind(), ErrorKind::TimedOut);
        assert!(!pending.route(&json!({ "id": id, "result": null })));
        writer.close();
        let mut received = Vec::new();
        reader.read_to_end(&mut received).await.unwrap();
        assert_eq!(received, expected);
        task.await.unwrap().unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn timeout_before_queue_admission_releases_id() {
        assert_unsent_timeout_releases_id(true).await;
    }

    #[tokio::test(start_paused = true)]
    async fn timeout_while_queued_releases_id_and_skips_request() {
        assert_unsent_timeout_releases_id(false).await;
    }

    #[tokio::test(start_paused = true)]
    async fn timeout_during_write_finishes_frame_cancels_and_swallows_late_reply() {
        let (sink, mut reader) = duplex(1);
        let (writer, task) = crate::FrameWriter::start(sink);
        let pending = PendingResponses::new();
        let id = json!("started");
        let error = pending
            .request(
                &writer,
                id.clone(),
                "test/request",
                Value::Null,
                Duration::from_secs(1),
            )
            .await
            .unwrap_err();
        assert_eq!(error.kind(), ErrorKind::TimedOut);
        writer.close();
        let mut bytes = Vec::new();
        reader.read_to_end(&mut bytes).await.unwrap();
        let request =
            json!({ "jsonrpc": "2.0", "method": "test/request", "id": id, "params": null });
        let cancel =
            json!({ "jsonrpc": "2.0", "method": "$/cancelRequest", "params": { "id": id } });
        assert_eq!(
            bytes,
            [crate::encode_lsp(&request), crate::encode_lsp(&cancel)]
                .concat()
                .as_bytes()
        );
        let late_reply = json!({ "id": id, "result": null });
        assert!(pending.has_owned_ids());
        assert!(pending.route(&late_reply));
        assert!(!pending.has_owned_ids());
        assert!(!pending.route(&late_reply));
        task.await.unwrap().unwrap();
    }

    #[test]
    fn routes_each_pending_response_once() {
        let pending = PendingResponses::new();
        let id = json!("proxy-owned-1");
        let receiver = pending.register(id.clone());
        let response = json!({ "jsonrpc": "2.0", "id": id, "result": "ok" });

        assert!(pending.route(&response));
        assert_eq!(receiver.blocking_recv().unwrap(), response);
        assert!(!pending.route(&response));
    }

    #[test]
    fn swallows_late_owned_responses_but_not_client_responses() {
        let pending = PendingResponses::new();
        let retired = json!("proxy-owned-late");
        pending.register(retired.clone());
        pending.cancel(&retired);

        let response = json!({
            "jsonrpc": "2.0",
            "id": "proxy-owned-late",
            "result": null
        });
        assert!(pending.route(&response));
        assert!(!pending.route(&response));
        assert!(!pending.route(&json!({
            "jsonrpc": "2.0",
            "id": 7,
            "result": null
        })));
        assert!(!pending.route(&json!({
            "jsonrpc": "2.0",
            "id": "proxy-owned-server-request",
            "method": "workspace/applyEdit",
            "params": {}
        })));
    }

    #[test]
    fn does_not_claim_unregistered_prefixed_ids() {
        let pending = PendingResponses::new();

        assert!(!pending.route(&json!({
            "jsonrpc": "2.0",
            "id": "proxy-owned-editor-request",
            "result": null
        })));
    }

    #[test]
    fn ownership_is_retained_until_a_response_arrives() {
        let pending = PendingResponses::new();
        for id in 0..=1024 {
            let id = json!(format!("proxy-owned-{id}"));
            pending.register(id.clone());
            pending.cancel(&id);
        }

        assert!(pending.route(&json!({
            "jsonrpc": "2.0",
            "id": "proxy-owned-0",
            "result": null
        })));
    }
}
