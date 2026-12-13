//! Serialize complete protocol frames and propagate backpressure to their producers.

use crate::encode_lsp;
use serde::Serialize;
use std::io;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncWrite, AsyncWriteExt};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

const QUEUE_CAPACITY: usize = 64;

struct Frame {
    bytes: Vec<u8>,
    flushed: Option<oneshot::Sender<()>>,
}

#[derive(Clone)]
pub struct FrameWriter {
    sender: Arc<Mutex<Option<mpsc::Sender<Frame>>>>,
}

impl FrameWriter {
    pub fn start(
        mut writer: impl AsyncWrite + Send + Unpin + 'static,
    ) -> (Self, JoinHandle<io::Result<()>>) {
        let (sender, mut frames) = mpsc::channel::<Frame>(QUEUE_CAPACITY);
        let task = tokio::spawn(async move {
            while let Some(frame) = frames.recv().await {
                // A request can time out while waiting in the queue.
                if frame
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
            },
            task,
        )
    }

    fn sender(&self) -> io::Result<mpsc::Sender<Frame>> {
        self.sender.lock().unwrap().clone().ok_or_else(closed)
    }

    async fn enqueue(&self, frame: Frame) -> io::Result<()> {
        self.sender()?.send(frame).await.map_err(|_| closed())
    }

    pub async fn send_raw(&self, bytes: Vec<u8>) -> io::Result<()> {
        self.enqueue(Frame {
            bytes,
            flushed: None,
        })
        .await
    }

    pub async fn send_value(&self, value: &impl Serialize) -> io::Result<()> {
        self.send_raw(encode_lsp(value).into_bytes()).await
    }

    /// Best-effort notifications cannot hold up a timeout or a synchronous logger.
    pub fn try_notify(&self, value: &impl Serialize) -> bool {
        self.sender().is_ok_and(|sender| {
            sender
                .try_send(Frame {
                    bytes: encode_lsp(value).into_bytes(),
                    flushed: None,
                })
                .is_ok()
        })
    }

    pub fn cancel(&self, id: &serde_json::Value) {
        self.try_notify(
            &serde_json::json!({"jsonrpc":"2.0","method":"$/cancelRequest","params":{"id":id}}),
        );
    }

    /// Wait for a complete frame to flush before continuing the exchange.
    pub async fn write(&self, bytes: Vec<u8>) -> io::Result<()> {
        let (flushed, done) = oneshot::channel();
        self.enqueue(Frame {
            bytes,
            flushed: Some(flushed),
        })
        .await?;
        done.await.map_err(|_| closed())
    }

    /// Close admission for every clone. The writer task drains all accepted frames.
    pub fn close(&self) {
        self.sender.lock().unwrap().take();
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
