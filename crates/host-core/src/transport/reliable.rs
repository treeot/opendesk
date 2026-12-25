//! Single-owner, tagged relay WebSocket channel.
//!
//! The WebSocket is split exactly once: one task owns the read half and
//! demultiplexes frames, and one task owns the write half.  Consumers receive
//! independent channels, so receiving media or setup traffic never requires a
//! lock held by the writer.

use super::TransportError;
use futures_util::{SinkExt, StreamExt};
use protocol::{frame, Tag};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{mpsc, oneshot, OwnedSemaphorePermit, Semaphore};
use tokio::task::JoinHandle;
use std::collections::VecDeque;
use std::sync::{atomic::{AtomicBool, Ordering}, Arc};
use tokio_tungstenite::{tungstenite::Message, WebSocketStream};

const CHANNEL_CAPACITY: usize = 128;
/// Upper bound on Data frames buffered while the consumer is slow/absent, so a
/// peer flooding Tag::Data cannot grow memory without limit. On overflow the
/// oldest pending Data frame is dropped.
const MAX_PENDING_DATA: usize = 256;
/// File transfers use 64 KiB chunks plus a small header and AEAD overhead.
/// This leaves room for larger future data messages and clipboard payloads.
const MAX_PENDING_DATA_BYTES: usize = 4 * 1024 * 1024 - MAX_DATA_BODY;
const MAX_PENDING_MEDIA_BYTES: usize = 8 * 1024 * 1024 - MAX_VIDEO_BODY;
const MAX_PENDING_MEDIA: usize = 128;
/// Video frames waiting for the media consumer. A consumer this far behind
/// gets new frames dropped (it sees a sequence gap and asks for a
/// keyframe) instead of an ever older backlog; audio and input are not
/// evicted by video.
const MAX_PENDING_VIDEO: usize = 3;
/// Video frames queued for or being written to the socket. A sender waits
/// for one to flush before queueing another, so on a slow link the host
/// encodes fresh frames instead of building seconds of queue, and control
/// frames never wait behind more than this many video frames.
pub const MAX_VIDEO_IN_FLIGHT: usize = 2;
/// Data bytes queued for or being written to the socket. Data goes out after
/// everything else, and senders wait once this much is queued, so a file
/// transfer cannot park megabytes in front of the socket.
const MAX_DATA_IN_FLIGHT: usize = 256 * 1024;
/// Video frames the writer sends in a row while data waits; then one data
/// frame goes out.
const VIDEO_BEFORE_DATA: usize = 2;
/// KEX messages are small SPAKE2 values; 4 KiB rejects malformed growth.
const MAX_KEX_BODY: usize = 4 * 1024;
/// Control is JSON ICE/monitor/auth traffic; 64 KiB is far above normal use.
const MAX_CONTROL_BODY: usize = 64 * 1024;
/// Encoded video frames are normally much smaller; 4 MiB bounds keyframes.
const MAX_VIDEO_BODY: usize = 4 * 1024 * 1024;
/// Opus is a 20 ms packet; 64 KiB is a generous malformed-packet ceiling.
const MAX_AUDIO_BODY: usize = 64 * 1024;
/// InputEvent encodings are at most 17 bytes; allow protocol headroom.
const MAX_INPUT_BODY: usize = 1024;
/// Data frames carry a 64 KiB file chunk plus framing/sealing overhead.
const MAX_DATA_BODY: usize = 256 * 1024;

/// A reliable tagged channel over a relay WebSocket.
pub struct ReliableChannel<S> {
    sender: ReliableSender,
    data_rx: Option<mpsc::Receiver<Vec<u8>>>,
    media_rx: Option<mpsc::Receiver<(Tag, Vec<u8>)>>,
    control_rx: Option<mpsc::Receiver<Vec<u8>>>,
    reader_task: JoinHandle<()>,
    writer_task: JoinHandle<()>,
    application_traffic_enabled: Arc<AtomicBool>,
    _stream: std::marker::PhantomData<S>,
}

/// Cloneable sending handle for the session's single WebSocket writer.
///
/// The writer serves three queues in priority order: control, kex, input and
/// audio first, then video, then data. Order is kept within each queue.
#[derive(Clone)]
pub struct ReliableSender {
    urgent_tx: mpsc::Sender<Outgoing>,
    video_tx: mpsc::Sender<Outgoing>,
    data_tx: mpsc::Sender<Outgoing>,
    video_budget: Arc<Semaphore>,
    data_budget: Arc<Semaphore>,
}

/// A wrapped frame for the writer. Video and data frames carry their
/// in-flight permit, released once the frame is written.
struct Outgoing {
    bytes: Vec<u8>,
    _permit: Option<OwnedSemaphorePermit>,
    /// Set by [`ReliableSender::flush`]: signalled once everything queued
    /// before it has been written.
    written: Option<oneshot::Sender<()>>,
}

/// The right to queue one video frame (see [`MAX_VIDEO_IN_FLIGHT`]).
pub struct VideoPermit(OwnedSemaphorePermit);

impl ReliableSender {
    pub async fn send_frame(&self, tag: Tag, body: &[u8]) -> Result<(), TransportError> {
        if is_video(tag) {
            let permit = self.video_permit().await?;
            return self.send_video_as(permit, tag, body).await;
        }
        let bytes = frame::wrap(tag, body);
        if tag == Tag::Data {
            // A frame larger than the budget waits for all of it.
            let cost = bytes.len().clamp(1, MAX_DATA_IN_FLIGHT) as u32;
            let permit = Arc::clone(&self.data_budget).acquire_many_owned(cost).await.map_err(|_| TransportError::Closed)?;
            return Self::queue(&self.data_tx, Outgoing { bytes, _permit: Some(permit), written: None }).await;
        }
        Self::queue(&self.urgent_tx, Outgoing { bytes, _permit: None, written: None }).await
    }

    /// Waits until fewer than [`MAX_VIDEO_IN_FLIGHT`] video frames are
    /// queued. Cancel safe.
    pub async fn video_permit(&self) -> Result<VideoPermit, TransportError> {
        Arc::clone(&self.video_budget)
            .acquire_owned()
            .await
            .map(VideoPermit)
            .map_err(|_| TransportError::Closed)
    }

    /// Queues a video frame using a permit from [`Self::video_permit`].
    pub async fn send_video(&self, permit: VideoPermit, body: &[u8]) -> Result<(), TransportError> {
        self.send_video_as(permit, Tag::Video, body).await
    }

    /// Like [`Self::send_video`] for `Tag::Video` or `Tag::VideoAux`. Both
    /// share the video queue and [`MAX_VIDEO_IN_FLIGHT`].
    pub async fn send_video_as(&self, permit: VideoPermit, tag: Tag, body: &[u8]) -> Result<(), TransportError> {
        debug_assert!(is_video(tag));
        Self::queue(&self.video_tx, Outgoing { bytes: frame::wrap(tag, body), _permit: Some(permit.0), written: None }).await
    }

    /// Waits until every frame queued before this call has been written to
    /// the socket. Call it before dropping the channel when the last frames
    /// matter (a rejection, a key confirmation), since dropping aborts the
    /// writer and discards whatever is still queued.
    pub async fn flush(&self) -> Result<(), TransportError> {
        // One marker per queue: each fires once its queue is written up to it.
        let mut done = Vec::with_capacity(3);
        for tx in [&self.data_tx, &self.video_tx, &self.urgent_tx] {
            let (written, signalled) = oneshot::channel();
            Self::queue(tx, Outgoing { bytes: Vec::new(), _permit: None, written: Some(written) }).await?;
            done.push(signalled);
        }
        for signalled in done {
            signalled.await.map_err(|_| TransportError::Closed)?;
        }
        Ok(())
    }

    async fn queue(tx: &mpsc::Sender<Outgoing>, outgoing: Outgoing) -> Result<(), TransportError> {
        tx.send(outgoing).await.map_err(|_| TransportError::Closed)
    }
}

impl<S> ReliableChannel<S>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    /// Start the reader and writer tasks for an already connected WebSocket.
    pub fn spawn(ws: WebSocketStream<S>) -> Self {
        let (sink, mut stream) = ws.split();
        let (urgent_tx, mut urgent_rx) = mpsc::channel::<Outgoing>(CHANNEL_CAPACITY);
        let (video_tx, mut video_rx) = mpsc::channel::<Outgoing>(CHANNEL_CAPACITY);
        let (data_out_tx, mut data_out_rx) = mpsc::channel::<Outgoing>(CHANNEL_CAPACITY);
        let video_budget = Arc::new(Semaphore::new(MAX_VIDEO_IN_FLIGHT));
        let data_budget = Arc::new(Semaphore::new(MAX_DATA_IN_FLIGHT));
        // One slot makes the staging-byte budgets below cover the channel too
        // (the slot is bounded by the largest frame for its path).
        let (data_tx, data_rx) = mpsc::channel::<Vec<u8>>(1);
        let (media_tx, media_rx) = mpsc::channel::<(Tag, Vec<u8>)>(1);
        let (control_tx, control_rx) = mpsc::channel(CHANNEL_CAPACITY);
        let application_traffic_enabled = Arc::new(AtomicBool::new(false));
        let reader_application_traffic_enabled = Arc::clone(&application_traffic_enabled);

        let writer_task = tokio::spawn(async move {
            let mut sink = sink;
            let mut share = DataShare::default();
            // Each frame's permit (if any) drops after it is written.
            loop {
                let (Outgoing { bytes, _permit, written }, class) = if share.data_first() {
                    tokio::select! {
                        biased;
                        Some(outgoing) = urgent_rx.recv() => (outgoing, Class::Urgent),
                        Some(outgoing) = data_out_rx.recv() => (outgoing, Class::Data),
                        Some(outgoing) = video_rx.recv() => (outgoing, Class::Video),
                        else => break,
                    }
                } else {
                    tokio::select! {
                        biased;
                        Some(outgoing) = urgent_rx.recv() => (outgoing, Class::Urgent),
                        Some(outgoing) = video_rx.recv() => (outgoing, Class::Video),
                        Some(outgoing) = data_out_rx.recv() => (outgoing, Class::Data),
                        else => break,
                    }
                };
                share.served(class, written.is_some());
                if let Some(written) = written {
                    let _ = written.send(());
                    continue;
                }
                if sink.send(Message::Binary(bytes.into())).await.is_err() {
                    break;
                }
            }
        });

        let reader_task = tokio::spawn(async move {
            let mut pending_data = VecDeque::new();
            let mut pending_data_bytes = 0usize;
            let mut pending_media = VecDeque::new();
            let mut pending_media_bytes = 0usize;
            loop {
                // Media first, then data, then the socket. A slow consumer of
                // one stream does not hold up the other.
                let message = tokio::select! {
                    biased;
                    permit = media_tx.reserve(), if !pending_media.is_empty() => {
                        let Ok(permit) = permit else { break };
                        let item: (Tag, Vec<u8>) = pending_media.pop_front().expect("pending media exists");
                        pending_media_bytes -= item.1.len();
                        permit.send(item);
                        continue;
                    }
                    permit = data_tx.reserve(), if !pending_data.is_empty() => {
                        let Ok(permit) = permit else { break };
                        let body: Vec<u8> = pending_data.pop_front().expect("pending data exists");
                        pending_data_bytes -= body.len();
                        permit.send(body);
                        continue;
                    }
                    message = stream.next() => message,
                };
                let Some(message) = message else { break };
                let bytes = match message {
                    Ok(Message::Binary(bytes)) => bytes,
                    // WebSocket-level pings (answered by tungstenite) and
                    // pongs are liveness traffic, and Text is not part of the
                    // protocol: none of them may tear the session down.
                    Ok(Message::Ping(_) | Message::Pong(_) | Message::Text(_) | Message::Frame(_)) => continue,
                    Ok(Message::Close(_)) | Err(_) => break,
                };
                let Some((tag, body)) = frame::unwrap(&bytes) else {
                    continue;
                };
                if body.len() > max_body_size(tag) { continue; }

                match tag {
                    // Data is reliable and ordered. A full data queue applies
                    // backpressure to Data delivery via the select! above, while
                    // the demux keeps reading media so a slow Data consumer
                    // cannot starve it. The pending buffer is bounded so a peer
                    // flooding Data at a wedged/absent consumer cannot grow
                    // memory without limit: on overflow the connection is closed
                    // so reliable file-transfer semantics are preserved.
                    Tag::Data => {
                        if !reader_application_traffic_enabled.load(Ordering::Acquire) { continue; }
                        if enqueue_data(&mut pending_data, &mut pending_data_bytes, body).is_err() { break; }
                    }
                    // Media is lossy under pressure (see `enqueue_media`).
                    Tag::Video | Tag::VideoAux | Tag::Audio | Tag::Input => {
                        if !reader_application_traffic_enabled.load(Ordering::Acquire) { continue; }
                        enqueue_media(&mut pending_media, &mut pending_media_bytes, tag, body);
                    }
                    // Control and Kex are setup/control payloads. The tag is
                    // intentionally removed here; both use the same body API.
                    Tag::Control | Tag::Kex => {
                        if control_tx.send(body.to_vec()).await.is_err() {
                            break;
                        }
                    }
                }
            }
        });

        Self {
            sender: ReliableSender { urgent_tx, video_tx, data_tx: data_out_tx, video_budget, data_budget },
            data_rx: Some(data_rx),
            media_rx: Some(media_rx),
            control_rx: Some(control_rx),
            reader_task,
            writer_task,
            application_traffic_enabled,
            _stream: std::marker::PhantomData,
        }
    }

    /// Queue a tagged frame for the single WebSocket writer.
    pub async fn send_frame(&self, tag: Tag, body: &[u8]) -> Result<(), TransportError> {
        self.sender.send_frame(tag, body).await
    }

    pub fn sender(&self) -> ReliableSender { self.sender.clone() }

    pub fn enable_application_traffic(&self) {
        self.application_traffic_enabled.store(true, Ordering::Release);
    }

    /// Take the ordered, reliable Data body stream.
    pub fn take_data_rx(&mut self) -> Option<mpsc::Receiver<Vec<u8>>> {
        self.data_rx.take()
    }

    /// Take the lossy Video/Audio/Input stream, retaining each frame's tag.
    pub fn take_media_rx(&mut self) -> Option<mpsc::Receiver<(Tag, Vec<u8>)>> {
        self.media_rx.take()
    }

    /// Take the setup/control body stream for Control and Kex frames.
    pub fn take_control_rx(&mut self) -> Option<mpsc::Receiver<Vec<u8>>> {
        self.control_rx.take()
    }
}

/// Writer queue a frame came from.
#[derive(Clone, Copy)]
enum Class { Urgent, Video, Data }

/// Keeps data moving on a link saturated by video: after
/// [`VIDEO_BEFORE_DATA`] video frames in a row, a waiting data frame goes
/// before the next video frame. Urgent frames always go first.
#[derive(Default)]
struct DataShare {
    video_streak: usize,
}

impl DataShare {
    fn data_first(&self) -> bool { self.video_streak >= VIDEO_BEFORE_DATA }

    /// Records a frame taken from `class`; flush markers do not count.
    fn served(&mut self, class: Class, marker: bool) {
        match class {
            Class::Video if !marker => self.video_streak += 1,
            Class::Data => self.video_streak = 0,
            _ => {}
        }
    }
}

fn is_video(tag: Tag) -> bool { matches!(tag, Tag::Video | Tag::VideoAux) }

fn max_body_size(tag: Tag) -> usize {
    match tag {
        Tag::Kex => MAX_KEX_BODY,
        Tag::Control => MAX_CONTROL_BODY,
        Tag::Video | Tag::VideoAux => MAX_VIDEO_BODY,
        Tag::Audio => MAX_AUDIO_BODY,
        Tag::Input => MAX_INPUT_BODY,
        Tag::Data => MAX_DATA_BODY,
    }
}

fn enqueue_data(queue: &mut VecDeque<Vec<u8>>, bytes: &mut usize, body: &[u8]) -> Result<(), ()> {
    if queue.len() >= MAX_PENDING_DATA || body.len() > MAX_PENDING_DATA_BYTES.saturating_sub(*bytes) { return Err(()); }
    let body = body.to_vec();
    *bytes += body.len();
    queue.push_back(body);
    Ok(())
}

/// Video beyond [`MAX_PENDING_VIDEO`] is dropped on arrival: the queued
/// frames stay decodable and the consumer detects the gap. Otherwise the
/// oldest items are dropped to stay within the count and byte budgets.
fn enqueue_media(queue: &mut VecDeque<(Tag, Vec<u8>)>, bytes: &mut usize, tag: Tag, body: &[u8]) {
    if body.len() > MAX_PENDING_MEDIA_BYTES { return; }
    if tag == Tag::Video && queue.iter().filter(|(queued, _)| *queued == Tag::Video).count() >= MAX_PENDING_VIDEO {
        return;
    }
    while queue.len() >= MAX_PENDING_MEDIA || (*bytes).saturating_add(body.len()) > MAX_PENDING_MEDIA_BYTES {
        if let Some((_, old_body)) = queue.pop_front() { *bytes -= old_body.len(); } else { break; }
    }
    let body = body.to_vec();
    *bytes += body.len();
    queue.push_back((tag, body));
}

impl<S> Drop for ReliableChannel<S> {
    fn drop(&mut self) {
        self.reader_task.abort();
        self.writer_task.abort();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::time::{timeout, Duration};
    use tokio_tungstenite::{tungstenite::protocol::Role, WebSocketStream};

    #[tokio::test]
    async fn flush_delivers_queued_frames_before_the_channel_is_dropped() {
        let (left, right) = tokio::io::duplex(64 * 1024);
        let left = WebSocketStream::from_raw_socket(left, Role::Client, None).await;
        let right = WebSocketStream::from_raw_socket(right, Role::Server, None).await;
        let a = ReliableChannel::spawn(left);
        let mut b = ReliableChannel::spawn(right);
        let mut control = b.take_control_rx().unwrap();
        let sender = a.sender();
        for i in 0..32u8 { sender.send_frame(Tag::Kex, &[i; 512]).await.unwrap(); }
        sender.flush().await.unwrap();
        drop(a);
        for i in 0..32u8 {
            let body = timeout(Duration::from_secs(1), control.recv()).await.unwrap().unwrap();
            assert_eq!(body, vec![i; 512]);
        }
    }

    #[tokio::test]
    async fn interleaved_data_and_media_are_demultiplexed_without_send_stall() {
        let (left, right) = tokio::io::duplex(64 * 1024);
        let left = WebSocketStream::from_raw_socket(left, Role::Client, None).await;
        let right = WebSocketStream::from_raw_socket(right, Role::Server, None).await;
        let a = ReliableChannel::spawn(left);
        let mut b = ReliableChannel::spawn(right);
        b.enable_application_traffic();
        let mut data_rx = b.take_data_rx().unwrap();
        let mut media_rx = b.take_media_rx().unwrap();

        let data_reader = tokio::spawn(async move {
            let mut received = Vec::new();
            for _ in 0..32 {
                received.push(data_rx.recv().await.unwrap());
            }
            received
        });
        let media_reader = tokio::spawn(async move {
            let mut received = Vec::new();
            for _ in 0..64 {
                received.push(media_rx.recv().await.unwrap());
            }
            received
        });

        let sends = async {
            for index in 0..32u8 {
                a.send_frame(Tag::Data, &[index]).await.unwrap();
                // Video is capped while the consumer lags (tested below);
                // input and audio are not.
                a.send_frame(Tag::Input, &[index + 32]).await.unwrap();
                a.send_frame(Tag::Audio, &[index + 64]).await.unwrap();
            }
        };
        timeout(Duration::from_secs(2), sends)
            .await
            .expect("interleaved sends must complete");

        let data = timeout(Duration::from_secs(2), data_reader).await.expect("data delivery").unwrap();
        let media = timeout(Duration::from_secs(2), media_reader).await.expect("media delivery").unwrap();
        assert_eq!(data, (0..32u8).map(|n| vec![n]).collect::<Vec<_>>());
        assert_eq!(
            media,
            (0..32u8).flat_map(|n| [(Tag::Input, vec![n + 32]), (Tag::Audio, vec![n + 64])])
                .collect::<Vec<_>>()
        );
    }

    #[tokio::test]
    async fn media_can_flow_while_data_consumer_is_wedged_until_data_queue_fills() {
        let (left, right) = tokio::io::duplex(64 * 1024);
        let left = WebSocketStream::from_raw_socket(left, Role::Client, None).await;
        let right = WebSocketStream::from_raw_socket(right, Role::Server, None).await;
        let a = ReliableChannel::spawn(left);
        let mut b = ReliableChannel::spawn(right);
        b.enable_application_traffic();
        let _data_rx = b.take_data_rx().unwrap();
        let mut media_rx = b.take_media_rx().unwrap();

        a.send_frame(Tag::Data, b"wedged consumer").await.unwrap();
        a.send_frame(Tag::Video, b"still flowing").await.unwrap();
        assert_eq!(
            timeout(Duration::from_secs(1), media_rx.recv())
                .await
                .unwrap(),
            Some((Tag::Video, b"still flowing".to_vec()))
        );
    }

    #[tokio::test]
    async fn data_flows_while_media_consumer_is_wedged() {
        let (left, right) = tokio::io::duplex(64 * 1024);
        let left = WebSocketStream::from_raw_socket(left, Role::Client, None).await;
        let right = WebSocketStream::from_raw_socket(right, Role::Server, None).await;
        let a = ReliableChannel::spawn(left);
        let mut b = ReliableChannel::spawn(right);
        b.enable_application_traffic();
        let _media_rx = b.take_media_rx().unwrap();
        let mut data_rx = b.take_data_rx().unwrap();
        a.send_frame(Tag::Audio, b"one").await.unwrap();
        a.send_frame(Tag::Audio, b"two").await.unwrap();
        for n in 0..4u8 {
            a.send_frame(Tag::Data, &[n]).await.unwrap();
        }
        for n in 0..4u8 {
            assert_eq!(timeout(Duration::from_secs(1), data_rx.recv()).await.unwrap(), Some(vec![n]));
        }
    }

    #[tokio::test]
    async fn control_overtakes_queued_data() {
        // The far end is not read yet, so the writer stalls on the first frame.
        let (left, right) = tokio::io::duplex(1024);
        let left = WebSocketStream::from_raw_socket(left, Role::Client, None).await;
        let a = ReliableChannel::spawn(left);
        let chunk = 60 * 1024;
        for n in 0..3u8 {
            a.send_frame(Tag::Data, &vec![n; chunk]).await.unwrap();
        }
        a.send_frame(Tag::Control, b"keyframe please").await.unwrap();
        tokio::task::yield_now().await;
        let mut raw = WebSocketStream::from_raw_socket(right, Role::Server, None).await;
        let mut order = Vec::new();
        while order.len() < 4 {
            let Message::Binary(bytes) = timeout(Duration::from_secs(2), raw.next()).await.unwrap().unwrap().unwrap() else { continue };
            let (tag, body) = frame::unwrap(&bytes).unwrap();
            order.push((tag, body[0]));
        }
        let data: Vec<u8> = order.iter().filter(|(tag, _)| *tag == Tag::Data).map(|(_, n)| *n).collect();
        assert_eq!(data, vec![0, 1, 2], "data keeps its order");
        let control = order.iter().position(|(tag, _)| *tag == Tag::Control).unwrap();
        assert!(control <= 1, "control waits for at most the frame being written: {order:?}");
    }

    #[test]
    fn data_gets_a_turn_after_a_run_of_video() {
        let mut share = DataShare::default();
        assert!(!share.data_first());
        share.served(Class::Video, true);
        share.served(Class::Urgent, false);
        for _ in 0..VIDEO_BEFORE_DATA {
            assert!(!share.data_first(), "video first while under its run");
            share.served(Class::Video, false);
        }
        assert!(share.data_first());
        share.served(Class::Urgent, false);
        assert!(share.data_first(), "urgent frames do not reset the run");
        share.served(Class::Data, false);
        assert!(!share.data_first());
    }

    #[tokio::test]
    async fn data_is_not_starved_by_saturating_video() {
        let (left, right) = tokio::io::duplex(16 * 1024);
        let left = WebSocketStream::from_raw_socket(left, Role::Client, None).await;
        let right = WebSocketStream::from_raw_socket(right, Role::Server, None).await;
        let a = ReliableChannel::spawn(left);
        let mut b = ReliableChannel::spawn(right);
        b.enable_application_traffic();
        let mut data_rx = b.take_data_rx().unwrap();
        let mut media_rx = b.take_media_rx().unwrap();
        tokio::spawn(async move { while media_rx.recv().await.is_some() {} });
        // Video is always waiting: a sender refills the queue as fast as
        // permits come back.
        let video = a.sender();
        let flood = tokio::spawn(async move {
            loop {
                if video.send_frame(Tag::Video, &[0; 8 * 1024]).await.is_err() { break; }
            }
        });
        tokio::task::yield_now().await;
        for n in 0..4u8 {
            timeout(Duration::from_secs(2), a.send_frame(Tag::Data, &[n; 1024])).await.expect("data queued").unwrap();
        }
        for n in 0..4u8 {
            assert_eq!(timeout(Duration::from_secs(2), data_rx.recv()).await.expect("data delivered"), Some(vec![n; 1024]));
        }
        flood.abort();
    }

    #[tokio::test]
    async fn video_aux_shares_the_video_budget() {
        let (left, _right) = tokio::io::duplex(1024);
        let left = WebSocketStream::from_raw_socket(left, Role::Client, None).await;
        let channel = ReliableChannel::spawn(left);
        let sender = channel.sender();
        let mut queued = 0;
        for _ in 0..MAX_VIDEO_IN_FLIGHT + 2 {
            if timeout(Duration::from_millis(100), sender.send_frame(Tag::VideoAux, &[0; 4096])).await.is_err() {
                break;
            }
            queued += 1;
        }
        assert_eq!(queued, MAX_VIDEO_IN_FLIGHT, "aux video waits for the video budget");
        timeout(Duration::from_millis(100), sender.send_frame(Tag::Control, b"keyframe please"))
            .await
            .expect("control does not wait behind aux video")
            .unwrap();
    }

    #[tokio::test]
    async fn data_in_flight_is_bounded_but_control_is_not() {
        let (left, _right) = tokio::io::duplex(1024);
        let left = WebSocketStream::from_raw_socket(left, Role::Client, None).await;
        let channel = ReliableChannel::spawn(left);
        let sender = channel.sender();
        let chunk = 64 * 1024;
        let mut queued = 0;
        for _ in 0..64 {
            if timeout(Duration::from_millis(100), sender.send_frame(Tag::Data, &vec![0; chunk])).await.is_err() {
                break;
            }
            queued += 1;
        }
        assert!(queued >= 1 && queued <= MAX_DATA_IN_FLIGHT / chunk, "queued {queued} data frames");
        timeout(Duration::from_millis(100), sender.send_frame(Tag::Control, b"pong"))
            .await
            .expect("control does not wait for the data budget")
            .unwrap();
    }

    #[tokio::test]
    async fn ping_pong_and_text_frames_do_not_close_the_channel() {
        let (left, right) = tokio::io::duplex(64 * 1024);
        let mut raw = WebSocketStream::from_raw_socket(left, Role::Client, None).await;
        let right = WebSocketStream::from_raw_socket(right, Role::Server, None).await;
        let mut channel = ReliableChannel::spawn(right);
        let mut control_rx = channel.take_control_rx().unwrap();

        raw.send(Message::Ping(b"are you there".to_vec().into())).await.unwrap();
        raw.send(Message::Pong(Vec::new().into())).await.unwrap();
        raw.send(Message::Text("not protocol".into())).await.unwrap();
        raw.send(Message::Binary(frame::wrap(Tag::Control, b"still open").into())).await.unwrap();
        assert_eq!(
            timeout(Duration::from_secs(1), control_rx.recv()).await.unwrap(),
            Some(b"still open".to_vec())
        );
    }

    #[test]
    fn byte_budgets_bound_data_and_drop_oldest_media() {
        let mut data = VecDeque::new();
        let mut data_bytes = 0;
        assert!(enqueue_data(&mut data, &mut data_bytes, &[1; MAX_PENDING_DATA_BYTES]).is_ok());
        assert!(enqueue_data(&mut data, &mut data_bytes, &[2]).is_err());
        assert_eq!(data_bytes, MAX_PENDING_DATA_BYTES);

        let mut media = VecDeque::new();
        let mut media_bytes = 0;
        enqueue_media(&mut media, &mut media_bytes, Tag::Audio, &[1; 1536 * 1024]);
        enqueue_media(&mut media, &mut media_bytes, Tag::Audio, &[2; 1536 * 1024]);
        enqueue_media(&mut media, &mut media_bytes, Tag::Audio, &[3; 1536 * 1024]);
        assert!(media_bytes <= MAX_PENDING_MEDIA_BYTES);
        assert_eq!(media.front().map(|(_, body)| body[0]), Some(2));
    }

    #[test]
    fn pending_video_is_capped_without_evicting_input() {
        let mut media = VecDeque::new();
        let mut bytes = 0;
        enqueue_media(&mut media, &mut bytes, Tag::Input, b"key down");
        for n in 0..5u8 {
            enqueue_media(&mut media, &mut bytes, Tag::Video, &[n]);
        }
        enqueue_media(&mut media, &mut bytes, Tag::Input, b"key up");
        // The oldest video frames are kept (still decodable), later ones dropped.
        let mut expected = vec![(Tag::Input, b"key down".to_vec())];
        expected.extend((0..MAX_PENDING_VIDEO as u8).map(|n| (Tag::Video, vec![n])));
        expected.push((Tag::Input, b"key up".to_vec()));
        assert_eq!(media.into_iter().collect::<Vec<_>>(), expected);
    }

    #[tokio::test]
    async fn video_in_flight_is_bounded_but_control_is_not() {
        // Nobody reads the far end, so the writer stalls after the duplex
        // buffer fills: queued video must then hold every permit.
        let (left, _right) = tokio::io::duplex(1024);
        let left = WebSocketStream::from_raw_socket(left, Role::Client, None).await;
        let channel = ReliableChannel::spawn(left);
        let sender = channel.sender();
        let mut permits = Vec::new();
        for _ in 0..MAX_VIDEO_IN_FLIGHT + 2 {
            match timeout(Duration::from_millis(100), sender.video_permit()).await {
                Ok(permit) => {
                    sender.send_video(permit.unwrap(), &[0; 4096]).await.unwrap();
                    permits.push(());
                }
                Err(_) => break,
            }
        }
        assert_eq!(permits.len(), MAX_VIDEO_IN_FLIGHT, "video beyond the budget must wait");
        timeout(Duration::from_millis(100), sender.send_frame(Tag::Control, b"keyframe please"))
            .await
            .expect("control frames do not wait for the video budget")
            .unwrap();
    }

    #[tokio::test]
    async fn video_permits_return_once_frames_are_written() {
        let (left, right) = tokio::io::duplex(1024 * 1024);
        let left = WebSocketStream::from_raw_socket(left, Role::Client, None).await;
        let right = WebSocketStream::from_raw_socket(right, Role::Server, None).await;
        let a = ReliableChannel::spawn(left);
        let mut b = ReliableChannel::spawn(right);
        b.enable_application_traffic();
        let mut media_rx = b.take_media_rx().unwrap();
        for n in 0..10u8 {
            timeout(Duration::from_secs(1), a.send_frame(Tag::Video, &[n])).await.expect("budget frees up").unwrap();
            assert_eq!(timeout(Duration::from_secs(1), media_rx.recv()).await.unwrap(), Some((Tag::Video, vec![n])));
        }
    }

    #[tokio::test]
    async fn preauth_and_oversized_frames_are_dropped_but_normal_frames_deliver() {
        let (left, right) = tokio::io::duplex(8 * 1024 * 1024);
        let left = WebSocketStream::from_raw_socket(left, Role::Client, None).await;
        let right = WebSocketStream::from_raw_socket(right, Role::Server, None).await;
        let a = ReliableChannel::spawn(left);
        let mut b = ReliableChannel::spawn(right);
        let mut media_rx = b.take_media_rx().unwrap();

        a.send_frame(Tag::Video, b"preauth").await.unwrap();
        assert!(timeout(Duration::from_millis(100), media_rx.recv()).await.is_err());
        b.enable_application_traffic();
        a.send_frame(Tag::Video, &vec![0; MAX_VIDEO_BODY + 1]).await.unwrap();
        a.send_frame(Tag::Video, b"normal").await.unwrap();
        assert_eq!(timeout(Duration::from_secs(1), media_rx.recv()).await.unwrap(), Some((Tag::Video, b"normal".to_vec())));
    }
}
