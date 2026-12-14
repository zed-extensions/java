//! Serialize complete protocol frames and propagate backpressure to their producers.

use crate::encode_lsp;
use serde::Serialize;
use std::io;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncWrite, AsyncWriteExt};
use tokio::sync::{mpsc, oneshot, OwnedSemaphorePermit, Semaphore};
use tokio::task::JoinHandle;

const QUEUE_CAPACITY: usize = 64;

struct Frame {
    bytes: Vec<u8>,
    started: Option<oneshot::Sender<()>>,
    flushed: Option<oneshot::Sender<()>>,
}

struct QueuedFrame {
    frame: Frame,
    slot: Option<OwnedSemaphorePermit>,
}

#[derive(Clone)]
pub struct FrameWriter {
    sender: Arc<Mutex<Option<mpsc::UnboundedSender<QueuedFrame>>>>,
    slots: Arc<Semaphore>,
}

impl FrameWriter {
    pub fn start(
        mut writer: impl AsyncWrite + Send + Unpin + 'static,
    ) -> (Self, JoinHandle<io::Result<()>>) {
        let (sender, mut frames) = mpsc::unbounded_channel::<QueuedFrame>();
        let task = tokio::spawn(async move {
            while let Some(QueuedFrame { frame, slot }) = frames.recv().await {
                drop(slot);
                if let Some(started) = frame.started {
                    // The timeout closes this channel to withdraw a request before its first write.
                    if started.send(()).is_err() {
                        continue;
                    }
                } else if frame
                    .flushed
                    .as_ref()
                    .is_some_and(oneshot::Sender::is_closed)
                {
                    continue;
                }
                writer.write_all(&frame.bytes).await?;
                writer.flush().await?;
                if let Some(flushed) = frame.flushed {
                    let _ = flushed.send(());
                }
            }
            Ok(())
        });
        (
            Self {
                sender: Arc::new(Mutex::new(Some(sender))),
                slots: Arc::new(Semaphore::new(QUEUE_CAPACITY)),
            },
            task,
        )
    }

    fn submit(&self, frame: Frame, slot: Option<OwnedSemaphorePermit>) -> io::Result<()> {
        self.sender
            .lock()
            .unwrap()
            .as_ref()
            .ok_or_else(closed)?
            .send(QueuedFrame { frame, slot })
            .map_err(|_| closed())
    }

    async fn enqueue(&self, frame: Frame) -> io::Result<()> {
        let slot = self
            .slots
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| closed())?;
        self.submit(frame, Some(slot))
    }

    pub async fn send_raw(&self, bytes: Vec<u8>) -> io::Result<()> {
        self.enqueue(Frame {
            bytes,
            started: None,
            flushed: None,
        })
        .await
    }

    pub async fn send_value(&self, value: &impl Serialize) -> io::Result<()> {
        self.send_raw(encode_lsp(value).into_bytes()).await
    }

    /// Best-effort notifications cannot hold up a synchronous logger.
    pub fn try_notify(&self, value: &impl Serialize) -> bool {
        self.slots.clone().try_acquire_owned().is_ok_and(|slot| {
            self.submit(
                Frame {
                    bytes: encode_lsp(value).into_bytes(),
                    started: None,
                    flushed: None,
                },
                Some(slot),
            )
            .is_ok()
        })
    }

    /// A cancellation for dispatched work must enter the same FIFO even when ordinary slots are full.
    pub fn cancel(&self, id: &serde_json::Value) {
        let value =
            serde_json::json!({"jsonrpc":"2.0","method":"$/cancelRequest","params":{"id":id}});
        let _ = self.submit(
            Frame {
                bytes: encode_lsp(&value).into_bytes(),
                started: None,
                flushed: None,
            },
            None,
        );
    }

    /// Wait for a complete frame to flush before continuing the exchange.
    pub async fn write(&self, bytes: Vec<u8>) -> io::Result<()> {
        self.write_frame(bytes, None).await
    }

    pub(super) async fn write_frame(
        &self,
        bytes: Vec<u8>,
        started: Option<oneshot::Sender<()>>,
    ) -> io::Result<()> {
        let (flushed, done) = oneshot::channel();
        self.enqueue(Frame {
            bytes,
            started,
            flushed: Some(flushed),
        })
        .await?;
        done.await.map_err(|_| closed())
    }

    /// Close admission for every clone. The writer task drains all accepted frames.
    pub fn close(&self) {
        self.sender.lock().unwrap().take();
        self.slots.close();
    }
}

fn closed() -> io::Error {
    io::Error::new(io::ErrorKind::BrokenPipe, "frame writer closed")
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{duplex, AsyncReadExt};

    #[tokio::test]
    async fn close_drains_complete_frames_in_order_for_all_clones() {
        let (sink, mut reader) = duplex(8);
        let (writer, task) = FrameWriter::start(sink);
        let clone = writer.clone();
        writer.send_raw(b"first".to_vec()).await.unwrap();
        clone.send_raw(b"second".to_vec()).await.unwrap();
        writer.close();
        assert!(clone.send_raw(b"third".to_vec()).await.is_err());
        let mut received = Vec::new();
        reader.read_to_end(&mut received).await.unwrap();
        assert_eq!(received, b"firstsecond");
        task.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn a_full_queue_resumes_in_order_when_the_sink_drains() {
        let (sink, mut reader) = duplex(1);
        let (writer, task) = FrameWriter::start(sink);
        writer.send_raw(vec![0; 4]).await.unwrap();
        assert_eq!(reader.read_u8().await.unwrap(), 0);
        for _ in 0..QUEUE_CAPACITY {
            writer.send_raw(vec![1]).await.unwrap();
        }
        let next = writer.send_raw(vec![2]);
        tokio::pin!(next);
        tokio::select! {
            biased;
            _ = &mut next => panic!("full queue admitted a frame"),
            _ = std::future::ready(()) => {}
        }
        let mut remaining = [0u8; 3];
        reader.read_exact(&mut remaining).await.unwrap();
        next.await.unwrap();
        writer.close();
        let mut frames = Vec::new();
        reader.read_to_end(&mut frames).await.unwrap();
        assert_eq!(frames, [vec![1; QUEUE_CAPACITY], vec![2]].concat());
        task.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn cancellation_keeps_its_place_when_the_queue_is_full() {
        let (sink, mut reader) = duplex(1);
        let (writer, task) = FrameWriter::start(sink);
        writer.send_raw(b"first".to_vec()).await.unwrap();
        assert_eq!(reader.read_u8().await.unwrap(), b'f');
        for _ in 0..QUEUE_CAPACITY {
            writer.send_raw(vec![1]).await.unwrap();
        }

        let id = serde_json::json!("symbol-search");
        writer.cancel(&id);
        let expected_cancel = encode_lsp(&serde_json::json!({
            "jsonrpc": "2.0", "method": "$/cancelRequest", "params": { "id": id }
        }));
        let drain = tokio::spawn(async move {
            let mut bytes = Vec::new();
            reader.read_to_end(&mut bytes).await.unwrap();
            bytes
        });
        writer.send_raw(b"next".to_vec()).await.unwrap();
        writer.close();
        assert_eq!(
            drain.await.unwrap(),
            [
                b"irst",
                vec![1; QUEUE_CAPACITY].as_slice(),
                expected_cancel.as_bytes(),
                b"next"
            ]
            .concat()
        );
        task.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn write_reports_a_disconnected_sink() {
        let (sink, reader) = duplex(1);
        drop(reader);
        let (writer, task) = FrameWriter::start(sink);
        assert_eq!(
            writer.write(vec![1]).await.unwrap_err().kind(),
            io::ErrorKind::BrokenPipe
        );
        assert!(task.await.unwrap().is_err());
        assert!(writer.send_raw(vec![2]).await.is_err());
    }
}
