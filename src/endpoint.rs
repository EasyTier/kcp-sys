use std::sync::{
    atomic::{AtomicBool, AtomicU32, AtomicU8, Ordering},
    Arc, Weak,
};
use std::time::Duration;

use bytes::{Bytes, BytesMut};
use dashmap::DashMap;
use parking_lot::Mutex;
use tokio::{
    select,
    sync::{mpsc::WeakSender, Notify},
    task::{AbortHandle, JoinSet},
    time::{timeout, Instant},
};
use tracing::Instrument;

use crate::{
    error::Error,
    ffi_safe::{Kcp, KcpConfig},
    packet_def::KcpPacket,
    state::{KcpConnectionFSM, PacketHeaderFlagManipulator},
};

pub type Sender<T> = tokio::sync::mpsc::Sender<T>;
pub type Receiver<T> = tokio::sync::mpsc::Receiver<T>;

pub type KcpPakcetSender = Sender<KcpPacket>;
pub type KcpPacketReceiver = Receiver<KcpPacket>;

pub type KcpStreamSender = Sender<BytesMut>;
pub type KcpStreamReceiver = Receiver<BytesMut>;

const RECV_OPEN: u8 = 0;
const RECV_FIN: u8 = 1;
pub(crate) const RECV_EOF: u8 = 2;
const RECV_RESET: u8 = 3;

const CONTROL_TIMEOUT: Duration = Duration::from_secs(60);
const CONTROL_RETRY: Duration = Duration::from_millis(200);
const CLOSE_RETENTION: Duration = Duration::from_secs(65);
const CLEANUP_INTERVAL: Duration = Duration::from_secs(10);
// Give the peer's periodic liveness check time to run after it stops hearing us.
const ABANDONED_CLOSE_RETENTION: Duration = CLOSE_RETENTION.saturating_add(CLEANUP_INTERVAL);
const REPLY_SYN_ACK: u8 = 1;
const REPLY_ACK: u8 = 2;
const REPLY_FIN_ACK: u8 = 4;

struct PendingControl {
    packet: KcpPacket,
    next_send: Instant,
    deadline: Instant,
    interval: Duration,
}

impl PendingControl {
    fn new(packet: KcpPacket, duration: Duration) -> Self {
        let now = Instant::now();
        Self {
            packet,
            next_send: now,
            deadline: now + duration,
            interval: CONTROL_RETRY,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ConnId {
    conv: u32,
    src_session_id: u32,
    dst_session_id: u32,
}

impl From<&KcpPacket> for ConnId {
    fn from(packet: &KcpPacket) -> Self {
        Self {
            conv: packet.header().conv(),
            src_session_id: packet.header().src_session_id(),
            dst_session_id: packet.header().dst_session_id(),
        }
    }
}

impl ConnId {
    fn fill_packet_header(&self, packet: &mut KcpPacket) {
        packet
            .mut_header()
            .set_conv(self.conv)
            .set_src_session_id(self.src_session_id)
            .set_dst_session_id(self.dst_session_id);
    }

    fn try_send_reset(&self, version: u8, output: &KcpPakcetSender) {
        let mut rst = KcpPacket::new(0);
        self.fill_packet_header(&mut rst);
        rst.mut_header().set_rst(true).set_version(version);
        let _ = output.try_send(rst);
    }
}

struct KcpConnectionInner {
    update_notifier: Notify,
    recv_notifier: Notify,
    send_notifier: Notify,

    has_new_input: AtomicBool,
    waiting_new_send_window: AtomicBool,
    recv_done: AtomicBool,
    recv_discarded: AtomicBool,
}

pub(crate) struct KcpRecvState {
    pub(crate) status: AtomicU8,
    pub(crate) stream_dropped: AtomicBool,
}

struct KcpConnection {
    conn_id: ConnId,
    kcp: Arc<Mutex<Box<Kcp>>>,

    inner: Arc<KcpConnectionInner>,

    send_sender: Option<Sender<BytesMut>>,
    send_receiver: Option<Receiver<BytesMut>>,
    send_channel: WeakSender<BytesMut>,

    recv_sender: Option<Sender<BytesMut>>,
    recv_receiver: Option<Receiver<BytesMut>>,
    recv_channel: WeakSender<BytesMut>,

    send_close_notifier: Arc<Notify>,
    recv_state: Arc<KcpRecvState>,
    abandoned_close_deadline: Option<Instant>,

    tasks: JoinSet<()>,
    // The updater and sender tasks; the receive task is not included.
    send_side: Vec<AbortHandle>,
}

impl KcpConnection {
    pub fn new(conn_id: ConnId) -> Result<Self, Error> {
        let kcp = Kcp::new(KcpConfig::new_turbo(conn_id.conv))?;

        let (send_sender, send_receiver) = tokio::sync::mpsc::channel(128);
        let (recv_sender, recv_receiver) = tokio::sync::mpsc::channel(128);

        Ok(Self {
            conn_id,
            kcp: Arc::new(Mutex::new(kcp)),

            inner: Arc::new(KcpConnectionInner {
                update_notifier: Notify::new(),
                recv_notifier: Notify::new(),
                send_notifier: Notify::new(),

                has_new_input: AtomicBool::new(false),
                waiting_new_send_window: AtomicBool::new(false),
                recv_done: AtomicBool::new(false),
                recv_discarded: AtomicBool::new(false),
            }),

            send_channel: send_sender.downgrade(),
            send_sender: Some(send_sender),
            send_receiver: Some(send_receiver),

            recv_channel: recv_sender.downgrade(),
            recv_sender: Some(recv_sender),
            recv_receiver: Some(recv_receiver),

            send_close_notifier: Arc::new(Notify::new()),
            recv_state: Arc::new(KcpRecvState {
                status: AtomicU8::new(RECV_OPEN),
                stream_dropped: AtomicBool::new(false),
            }),
            abandoned_close_deadline: None,

            tasks: JoinSet::new(),
            send_side: Vec::new(),
        })
    }

    pub fn run(
        &mut self,
        output_sender: KcpPakcetSender,
        version: u8,
        data: Weak<KcpEndpointData>,
    ) {
        let conn_id = self.conn_id;
        self.kcp
            .lock()
            .set_output_cb(Box::new(move |conv, data: BytesMut| {
                let mut kcp_packet = KcpPacket::new_with_payload(&data);
                conn_id.fill_packet_header(&mut kcp_packet);
                kcp_packet
                    .mut_header()
                    .set_data(true)
                    .set_ack(true)
                    .set_version(version);
                tracing::trace!(?conv, "sending output data: {:?}", kcp_packet);
                if let Err(e) = output_sender.try_send(kcp_packet) {
                    tracing::debug!(?e, ?conn_id, "send output data failed");
                }
                Ok(())
            }));

        // kcp updater
        let inner = self.inner.clone();
        let kcp = self.kcp.clone();
        let recv_state = self.recv_state.clone();
        let updater = self.tasks.spawn(async move {
            loop {
                let next_update_ms = kcp.lock().next_update_delay_ms();
                select! {
                    _ = tokio::time::sleep(tokio::time::Duration::from_millis(next_update_ms as u64)) => {}
                    _ = inner.update_notifier.notified() => {}
                }

                kcp.lock().update();

                if inner.has_new_input.swap(false, std::sync::atomic::Ordering::SeqCst) {
                    inner.recv_notifier.notify_one();
                }

                if inner.waiting_new_send_window.swap(false, std::sync::atomic::Ordering::SeqCst) {
                    inner.send_notifier.notify_one();
                }

                if recv_state.status.load(Ordering::Acquire) != RECV_OPEN {
                    inner.recv_notifier.notify_one();
                }
            }
        });

        // handle packet send
        let kcp = self.kcp.clone();
        let inner = self.inner.clone();
        let mut send_receiver = self.send_receiver.take().unwrap();
        let send_close_notifier = self.send_close_notifier.clone();
        let sender = self.tasks.spawn(
            async move {
                while let Some(data) = send_receiver.recv().await {
                    loop {
                        let (waitsnd, sndwnd) = {
                            let kcp = kcp.lock();
                            (kcp.waitsnd(), kcp.sendwnd())
                        };
                        if waitsnd > 2 * sndwnd {
                            inner
                                .waiting_new_send_window
                                .store(true, std::sync::atomic::Ordering::SeqCst);
                            inner.send_notifier.notified().await;
                        } else {
                            break;
                        }
                    }
                    kcp.lock().send(data.freeze()).unwrap();
                    kcp.lock().flush();
                    inner.update_notifier.notify_one();
                }

                tracing::debug!(
                    ?conn_id,
                    "connection packet sender close, waiting for waitsnd to be 0"
                );

                // waiting for waitsnd to be 0
                while kcp.lock().waitsnd() > 0 {
                    inner
                        .waiting_new_send_window
                        .store(true, std::sync::atomic::Ordering::SeqCst);
                    inner.send_notifier.notified().await;
                }

                send_close_notifier.notify_one();
                tracing::debug!(?conn_id, "connection packet send task done");
            }
            .instrument(tracing::trace_span!("send_task", conn = ?conn_id)),
        );
        self.send_side = vec![updater, sender];

        // handle packet recv
        let kcp = self.kcp.clone();
        let inner = self.inner.clone();
        let conn_id = self.conn_id;
        let recv_sender = self.recv_sender.take().unwrap();
        let recv_state = self.recv_state.clone();
        self.tasks.spawn(
            async move {
                let mut buf = BytesMut::new();
                loop {
                    // Observe FIN before inspecting the queue: a FIN arriving
                    // after an empty peek must not make that stale peek EOF.
                    let state = recv_state.status.load(Ordering::Acquire);
                    let peeksize = kcp.lock().peeksize();
                    if peeksize <= 0 {
                        // FIN is sent only after KCP acknowledges all bytes. Drain
                        // those bytes before publishing EOF to the stream.
                        if state != RECV_OPEN {
                            let _ = recv_state.status.compare_exchange(
                                RECV_FIN,
                                RECV_EOF,
                                Ordering::AcqRel,
                                Ordering::Acquire,
                            );
                            break;
                        }
                        tracing::trace!("recv nothing, wait for next update");
                        inner.recv_notifier.notified().await;
                        continue;
                    };

                    if buf.capacity() < peeksize as usize {
                        buf.reserve(std::cmp::max(peeksize as usize, 4096));
                    }
                    kcp.lock().recv(&mut buf).unwrap();
                    tracing::trace!("recv data ({}): {:?}", buf.len(), buf);
                    assert_ne!(0, buf.len());
                    if recv_sender.send(buf.split()).await.is_err() {
                        // The peer is sending data the application can no longer read.
                        // The control task resets it after local data is delivered.
                        inner.recv_discarded.store(true, Ordering::Release);
                        break;
                    }
                }

                inner.recv_done.store(true, Ordering::Release);
                // Let cleanup see the finished task before it judges the connection.
                if let Some(data) = data.upgrade() {
                    data.control_notify.notify_one();
                }
                tracing::debug!(?conn_id, "connection packet recv task done");
            }
            .instrument(tracing::trace_span!("recv_task", conn = ?conn_id)),
        );
    }

    fn handle_input(&mut self, packet: &KcpPacket) -> Result<(), Error> {
        {
            let mut kcp = self.kcp.lock();
            let pending = self.abandoned_close_deadline.map(|_| kcp.waitsnd());
            kcp.handle_input(packet.payload())?;
            if pending.is_some_and(|before| kcp.waitsnd() < before) {
                self.abandoned_close_deadline = Some(Instant::now() + CONTROL_TIMEOUT);
            }
        }
        self.inner
            .has_new_input
            .store(true, std::sync::atomic::Ordering::SeqCst);
        self.inner.update_notifier.notify_one();
        Ok(())
    }

    fn send_sender(&mut self) -> KcpStreamSender {
        self.send_sender.take().unwrap()
    }

    fn recv_receiver(&mut self) -> KcpStreamReceiver {
        self.recv_receiver.take().unwrap()
    }

    fn send_close_notifier(&self) -> Arc<Notify> {
        self.send_close_notifier.clone()
    }

    fn close_recv(&self, reset: bool) {
        if reset {
            self.recv_state.status.store(RECV_RESET, Ordering::Release);
        } else {
            let _ = self.recv_state.status.compare_exchange(
                RECV_OPEN,
                RECV_FIN,
                Ordering::AcqRel,
                Ordering::Acquire,
            );
        }
        self.inner.recv_notifier.notify_one();
    }

    fn recv_drained(&self) -> bool {
        self.inner.recv_done.load(Ordering::Acquire)
    }

    fn recv_discarded(&self) -> bool {
        self.inner.recv_discarded.load(Ordering::Acquire)
    }

    fn write_closed(&self) -> bool {
        // The sender task may still be waiting for window space before it can
        // observe the closed channel and drain queued writes.
        self.send_channel.strong_count() == 0
    }

    fn read_abandoned(&self) -> bool {
        self.recv_state.stream_dropped.load(Ordering::Acquire)
            || self.recv_discarded()
            || self
                .recv_channel
                .upgrade()
                .is_some_and(|sender| sender.is_closed())
    }

    fn abandoned_close_expired(&mut self, now: Instant, next: &mut Instant) -> bool {
        if self.abandoned_close_deadline.is_none() && self.write_closed() && self.read_abandoned() {
            self.abandoned_close_deadline = Some(now + CONTROL_TIMEOUT);
        }
        let Some(deadline) = self.abandoned_close_deadline else {
            return false;
        };
        if now >= deadline {
            return true;
        }
        *next = (*next).min(deadline);
        false
    }

    /// Whether the application has taken the receive channel.
    fn recv_claimed(&self) -> bool {
        self.recv_receiver.is_none()
    }

    /// Stops output and fails local writes, but keeps the receive task
    /// delivering data that KCP has already acknowledged.
    fn stop_send(&self) {
        for task in &self.send_side {
            task.abort();
        }
    }
}

impl Drop for KcpConnection {
    fn drop(&mut self) {
        self.send_close_notifier.notify_one();
    }
}

impl PacketHeaderFlagManipulator for KcpPacket {
    fn has_syn(&self) -> bool {
        self.header().is_syn()
    }

    fn has_ack(&self) -> bool {
        self.header().is_ack()
    }

    fn has_fin(&self) -> bool {
        self.header().is_fin()
    }

    fn has_rst(&self) -> bool {
        self.header().is_rst()
    }

    fn has_data(&self) -> bool {
        self.header().is_data()
    }

    fn set_syn(&mut self, value: bool) {
        self.mut_header().set_syn(value);
    }

    fn set_ack(&mut self, value: bool) {
        self.mut_header().set_ack(value);
    }

    fn set_fin(&mut self, value: bool) {
        self.mut_header().set_fin(value);
    }

    fn set_rst(&mut self, value: bool) {
        self.mut_header().set_rst(value);
    }

    fn set_data(&mut self, value: bool) {
        self.mut_header().set_data(value);
    }
}

struct KcpConnectionState {
    fsm: KcpConnectionFSM,
    notify: Arc<Notify>,
    conn_data: Bytes,
    last_pong: std::time::Instant,
    pending_accept: bool,
    claim_deadline: Option<Instant>,
    version: u8,
    control: Option<PendingControl>,
    replies: u8,
    reply_deadline: Option<Instant>,
    next_reply: Instant,
    fin_sent: bool,
    fin_acked: bool,
    closed_until: Option<Instant>,
    reset: bool,
}

impl std::fmt::Debug for KcpConnectionState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KcpConnectionState")
            .field("fsm", &self.fsm)
            .finish()
    }
}

impl KcpConnectionState {
    fn new(fsm: KcpConnectionFSM) -> Self {
        Self {
            fsm,
            notify: Arc::new(Notify::new()),
            conn_data: Bytes::new(),
            last_pong: std::time::Instant::now(),
            pending_accept: false,
            claim_deadline: None,
            version: 0,
            control: None,
            replies: 0,
            reply_deadline: None,
            next_reply: Instant::now(),
            fin_sent: false,
            fin_acked: false,
            closed_until: None,
            reset: false,
        }
    }

    fn reply(&mut self, reply: u8) {
        if self.replies == 0 {
            self.reply_deadline = Some(Instant::now() + CONTROL_TIMEOUT);
            self.next_reply = Instant::now();
        }
        self.replies |= reply;
    }

    fn accepts(&self, packet: &KcpPacket) -> bool {
        if self.version == 0 {
            return !packet.header().is_fin_ack();
        }
        let hdr = packet.header();
        if !Self::valid_reliable_packet(packet) {
            return false;
        }
        if matches!(self.fsm, KcpConnectionFSM::SynSent) {
            return hdr.version() <= 1 && (Self::is_syn_ack(packet) || hdr.is_rst());
        }
        hdr.version() == 1
    }

    fn valid_reliable_packet(packet: &KcpPacket) -> bool {
        let flags = packet.header().flags();
        matches!(flags, 1 | 3 | 4 | 10 | 16 | 32 | 96 | 128)
            && (matches!(flags, 1 | 10) || packet.payload().is_empty())
    }

    fn is_syn_ack(packet: &KcpPacket) -> bool {
        packet.header().flags() == 3 && packet.payload().is_empty()
    }

    fn handle_packet(&mut self, packet: &KcpPacket) -> Result<Option<KcpPacket>, Error> {
        self.notify_pong();
        if self.version == 1 {
            return self.handle_reliable_packet(packet);
        }
        let mut out_packet = None;
        let old_state = self.fsm;
        let _ = self.fsm.handle_packet(packet, &mut out_packet);
        if old_state != self.fsm {
            self.notify.notify_one();
            return Ok(out_packet);
        }
        Ok(None)
    }

    fn handle_reliable_packet(&mut self, packet: &KcpPacket) -> Result<Option<KcpPacket>, Error> {
        let hdr = packet.header();
        if self.closed_until.is_some() {
            if hdr.is_fin() && packet.payload().is_empty() {
                self.reply(REPLY_FIN_ACK);
            }
            return Ok(None);
        }
        if hdr.is_fin_ack() {
            if packet.payload().is_empty() && self.fin_sent {
                self.fin_acked = true;
                self.control = None;
            }
            return Ok(None);
        }
        if Self::is_syn_ack(packet) {
            if matches!(self.fsm, KcpConnectionFSM::SynSent) {
                self.version = hdr.version();
                self.control = None;
                let mut out = None;
                self.fsm.handle_packet(packet, &mut out)?;
                self.notify.notify_one();
                if self.version == 0 {
                    return Ok(out);
                }
            }
            self.reply(REPLY_ACK);
            return Ok(None);
        }
        if hdr.is_syn()
            && !hdr.is_ack()
            && !hdr.is_data()
            && !hdr.is_fin()
            && !hdr.is_rst()
            && packet.payload() == self.conn_data.as_ref()
        {
            self.reply(REPLY_SYN_ACK);
            return Ok(None);
        }
        if hdr.is_fin()
            && !hdr.is_syn()
            && !hdr.is_ack()
            && !hdr.is_data()
            && !hdr.is_rst()
            && packet.payload().is_empty()
        {
            if matches!(self.fsm, KcpConnectionFSM::SynReceived) {
                // Empty streams can close before their final handshake ACK arrives.
                self.fsm = KcpConnectionFSM::PeerClosed;
                self.control = None;
            } else if matches!(self.fsm, KcpConnectionFSM::Established) {
                self.fsm = KcpConnectionFSM::PeerClosed;
            } else if matches!(self.fsm, KcpConnectionFSM::LocalClosed) {
                self.fsm = KcpConnectionFSM::Closed;
            }
            self.reply(REPLY_FIN_ACK);
            return Ok(None);
        }
        let old = self.fsm;
        let mut out = None;
        let ret = self.fsm.handle_packet(packet, &mut out);
        if hdr.is_rst() {
            self.reset = true;
        }
        if old != self.fsm {
            if matches!(old, KcpConnectionFSM::SynReceived) || hdr.is_rst() {
                self.control = None;
            }
            self.notify.notify_one();
        }
        ret?;
        Ok(out)
    }

    fn notify(&self) -> Arc<Notify> {
        self.notify.clone()
    }

    fn is_established(&self) -> bool {
        matches!(self.fsm, KcpConnectionFSM::Established)
    }

    fn is_peer_closed(&self) -> bool {
        matches!(
            self.fsm,
            KcpConnectionFSM::PeerClosed | KcpConnectionFSM::Closed
        )
    }

    fn is_closed(&self) -> bool {
        matches!(self.fsm, KcpConnectionFSM::Closed)
    }

    fn retain_reset(&mut self) {
        self.fsm = KcpConnectionFSM::Closed;
        self.reset = true;
        self.pending_accept = false;
        self.control = None;
        self.closed_until = Some(Instant::now() + CLOSE_RETENTION);
    }

    fn retain_abandoned_close(&mut self, now: Instant) {
        self.fsm = KcpConnectionFSM::Closed;
        self.control = None;
        self.reset = false;
        self.closed_until = Some(now + ABANDONED_CLOSE_RETENTION);
    }

    fn set_data(&mut self, data: Bytes) {
        self.conn_data = data;
    }

    fn notify_pong(&mut self) {
        self.last_pong = std::time::Instant::now();
    }

    fn is_pong_timeout(&self) -> bool {
        self.last_pong.elapsed() > std::time::Duration::from_secs(60)
    }

    fn poll_control(&mut self, conn_id: ConnId, output: &KcpPakcetSender, now: Instant) -> Instant {
        let mut next = now + Duration::from_secs(10);
        if let Some(control) = self.control.as_mut() {
            if now >= control.deadline {
                tracing::debug!(?conn_id, packet = ?control.packet.header(), "control request timed out");
                self.reset = true;
                return now;
            }
            if now >= control.next_send {
                match output.try_send(control.packet.clone()) {
                    Ok(()) => {
                        self.fin_sent |= control.packet.header().is_fin();
                        control.next_send = now + control.interval;
                        control.interval = (control.interval * 2).min(Duration::from_secs(2));
                    }
                    Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => {
                        control.next_send = now + Duration::from_millis(25);
                    }
                    Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {
                        self.reset = true;
                        return now;
                    }
                }
            }
            next = next.min(control.next_send).min(control.deadline);
        }
        if let Some(deadline) = self.reply_deadline {
            if now >= deadline {
                self.replies = 0;
                self.reply_deadline = None;
            } else {
                if now >= self.next_reply {
                    for reply in [REPLY_SYN_ACK, REPLY_ACK, REPLY_FIN_ACK] {
                        if self.replies & reply == 0 {
                            continue;
                        }
                        let mut packet = KcpPacket::new(0);
                        conn_id.fill_packet_header(&mut packet);
                        packet.mut_header().set_version(1);
                        match reply {
                            REPLY_SYN_ACK => {
                                packet.mut_header().set_syn(true).set_ack(true);
                            }
                            REPLY_ACK => {
                                packet.mut_header().set_ack(true).set_data(true);
                            }
                            REPLY_FIN_ACK => {
                                packet.mut_header().set_fin_ack();
                            }
                            _ => unreachable!(),
                        }
                        match output.try_send(packet) {
                            Ok(()) => self.replies &= !reply,
                            Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => break,
                            Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {
                                self.reset = true;
                                return now;
                            }
                        }
                    }
                    self.next_reply = now + Duration::from_millis(25);
                }
                if self.replies == 0 {
                    self.reply_deadline = None;
                } else {
                    next = next.min(self.next_reply).min(deadline);
                }
            }
        }
        next
    }
}

/// Runs where a reset decides whether to keep a connection.
#[cfg(test)]
type ResetHook = Box<dyn FnOnce(&KcpEndpointData) + Send>;

struct KcpEndpointData {
    cur_conv: AtomicU32,
    conn_map: DashMap<ConnId, KcpConnection>,
    state_map: DashMap<ConnId, KcpConnectionState>,
    control_notify: Notify,
    #[cfg(test)]
    reset_hook: Mutex<Option<ResetHook>>,
}

impl KcpEndpointData {
    fn new() -> Self {
        Self {
            cur_conv: AtomicU32::new(rand::random()),
            conn_map: DashMap::new(),
            state_map: DashMap::new(),
            control_notify: Notify::new(),
            #[cfg(test)]
            reset_hook: Mutex::new(None),
        }
    }

    #[cfg(test)]
    fn run_reset_hook(&self) {
        let hook = self.reset_hook.lock().take();
        if let Some(hook) = hook {
            hook(self);
        }
    }
}

struct Connecting<'a> {
    data: &'a KcpEndpointData,
    conn_id: ConnId,
    notify: Arc<Notify>,
    complete: bool,
}

impl Drop for Connecting<'_> {
    fn drop(&mut self) {
        if self.complete {
            return;
        }
        if let dashmap::mapref::entry::Entry::Occupied(entry) =
            self.data.state_map.entry(self.conn_id)
        {
            if Arc::ptr_eq(&entry.get().notify, &self.notify) {
                if let Some((_, conn)) = self.data.conn_map.remove(&self.conn_id) {
                    conn.close_recv(true);
                }
                entry.remove();
            }
        }
        self.data.control_notify.notify_one();
    }
}

pub type KcpConfigFactory = Box<dyn Fn(u32) -> KcpConfig + Send + Sync>;

pub struct KcpEndpoint {
    id: u64,
    data: Arc<KcpEndpointData>,

    input_sender: KcpPakcetSender,
    input_receiver: Option<KcpPacketReceiver>,

    output_sender: KcpPakcetSender,
    output_receiver: Option<KcpPacketReceiver>,

    new_conn_sender: tokio::sync::mpsc::Sender<ConnId>,
    new_conn_receiver: Arc<tokio::sync::Mutex<tokio::sync::mpsc::Receiver<ConnId>>>,

    kcp_config_factory: KcpConfigFactory,

    tasks: JoinSet<()>,
}

impl std::fmt::Debug for KcpEndpoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("KcpEndpoint").field("id", &self.id).finish()
    }
}

impl Default for KcpEndpoint {
    fn default() -> Self {
        Self::new()
    }
}

impl KcpEndpoint {
    pub fn new() -> Self {
        let (input_sender, input_receiver) = tokio::sync::mpsc::channel(1024);
        let (output_sender, output_receiver) = tokio::sync::mpsc::channel(1024);
        let (new_conn_sender, new_conn_receiver) = tokio::sync::mpsc::channel(4);

        Self {
            id: rand::random(),
            data: Arc::new(KcpEndpointData::new()),

            input_sender,
            input_receiver: Some(input_receiver),

            output_sender,
            output_receiver: Some(output_receiver),

            new_conn_sender,
            new_conn_receiver: Arc::new(tokio::sync::Mutex::new(new_conn_receiver)),

            kcp_config_factory: Box::new(KcpConfig::new_turbo),

            tasks: JoinSet::new(),
        }
    }

    pub fn set_kcp_config_factory(&mut self, factory: KcpConfigFactory) {
        self.kcp_config_factory = factory;
    }

    async fn try_handle_pingpong(
        data: &KcpEndpointData,
        packet: &KcpPacket,
        output_sender: &KcpPakcetSender,
    ) -> bool {
        let hdr = packet.header();

        if hdr.is_ping() && !hdr.is_pong() {
            let conn_id = ConnId::from(packet);
            let need_send_pong = match data.state_map.get(&conn_id) {
                // Cleanup may have closed the connection after the initial
                // input check. Retained reliable closes stay silent on ping.
                Some(state) if hdr.version() == 1 && state.is_closed() => return true,
                Some(state) => !state.is_closed(),
                None => false,
            };

            let mut out_packet = packet.clone();
            if need_send_pong {
                out_packet.mut_header().set_pong(true);
            } else {
                out_packet.mut_header().set_ping(false);
                out_packet.mut_header().set_rst(true);
            };

            tracing::trace!("sending pong packet: {:?}", out_packet);
            if hdr.version() == 1 {
                // Heartbeats are periodic; a full output queue must not stall
                // control input and prevent ACK/FIN processing.
                if let Err(e) = output_sender.try_send(out_packet) {
                    tracing::debug!(?e, "send pong packet failed");
                }
            } else if let Err(e) = output_sender.send(out_packet).await {
                tracing::error!(?e, "send pong packet failed");
            }
        }

        // all incoming packet should update pong time
        let conv = ConnId::from(packet);
        if let Some(mut state) = data.state_map.get_mut(&conv) {
            state.notify_pong();
        }

        packet.header().is_ping()
    }

    pub async fn run(&mut self) {
        let mut input_receiver = self.input_receiver.take().unwrap();
        let data = self.data.clone();
        let output_sender = self.output_sender.clone();
        let new_conn_sender = self.new_conn_sender.clone();

        self.tasks.spawn(
            async move {
                while let Some(packet) = input_receiver.recv().await {
                    tracing::trace!("recv packet: {:?}", packet);
                    let conv = ConnId::from(&packet);
                    if let Some(mut state) = data.state_map.get_mut(&conv) {
                        if matches!(state.fsm, KcpConnectionFSM::SynSent)
                            && KcpConnectionState::is_syn_ack(&packet)
                            && packet.header().version() > 1
                        {
                            state.version = packet.header().version();
                            state.fsm = KcpConnectionFSM::Closed;
                            state.control = None;
                            state.notify.notify_one();
                            continue;
                        }
                        if !state.accepts(&packet) {
                            continue;
                        }
                        if state.reset && state.closed_until.is_some() {
                            if !packet.header().is_rst() {
                                conv.try_send_reset(state.version, &output_sender);
                            }
                            continue;
                        }
                        if state.version == 1 && state.is_closed() && packet.header().is_ping() {
                            continue;
                        }
                    }
                    if Self::try_handle_pingpong(&data, &packet, &output_sender).await {
                        continue;
                    }

                    let conv = ConnId::from(&packet);
                    if packet.header().is_data() && !packet.payload().is_empty() {
                        if let Some(mut conn) = data.conn_map.get_mut(&conv) {
                            if let Err(e) = conn.handle_input(&packet) {
                                tracing::error!(?e, ?conv, "handle input on connection failed");
                            } else {
                                tracing::trace!(?conv, "handle input on connection done");
                            }
                        } else {
                            tracing::debug!(
                                ?conv,
                                ?packet,
                                "no conn for conv when handling data packet"
                            );
                        }
                    }

                    let mut state_ref = data.state_map.get_mut(&conv);
                    let state = state_ref.as_deref_mut();
                    let mut out_packet: Option<KcpPacket> = None;
                    if let Some(state) = state {
                        let was_syn_received = matches!(state.fsm, KcpConnectionFSM::SynReceived);
                        // The peer sends FIN only after KCP has acknowledged all its
                        // data, so a later reset must not discard that data.
                        let peer_finished = !state.reset && state.is_peer_closed();
                        let ret = state.handle_packet(&packet);
                        tracing::trace!(?conv, ?state, "handle packet for conn, ret: {:?}", ret);
                        if let Ok(pkt) = ret {
                            out_packet = pkt;
                        }

                        if was_syn_received
                            && (state.is_established()
                                || matches!(state.fsm, KcpConnectionFSM::PeerClosed))
                        {
                            // The channel is only a notification; retain ownership of
                            // every pending accept even when its capacity is exhausted.
                            state.pending_accept = true;
                            let _ = new_conn_sender.try_send(conv);
                        }

                        if state.is_peer_closed() {
                            tracing::debug!(?conv, "peer half closed, close recv");
                            if let Some(conn) = data.conn_map.get_mut(&conv) {
                                conn.close_recv(packet.header().is_rst() && !peer_finished)
                            }
                        }

                        if state.is_closed() && packet.header().is_rst() {
                            // After FIN, a reset only stops sending. Cleanup removes
                            // the connection once the application has read to EOF.
                            // A stream the application never claimed is aborted.
                            // Decide and remove under one entry lock, so the stream
                            // cannot be claimed in between.
                            let had_conn = match data.conn_map.entry(conv) {
                                dashmap::mapref::entry::Entry::Occupied(conn) => {
                                    let draining = peer_finished && conn.get().recv_claimed() && {
                                        conn.get().stop_send();
                                        !conn.get().recv_drained()
                                    };
                                    #[cfg(test)]
                                    data.run_reset_hook();
                                    if !draining {
                                        conn.remove();
                                    }
                                    true
                                }
                                dashmap::mapref::entry::Entry::Vacant(_) => false,
                            };
                            if had_conn || state.pending_accept {
                                state.retain_reset();
                                data.control_notify.notify_one();
                            }
                        }
                        if state.version == 1
                            && (state.replies != 0
                                || state.reset
                                || was_syn_received
                                || packet.header().is_fin_ack())
                        {
                            data.control_notify.notify_one();
                        }
                    } else {
                        if packet.header().version() == 1
                            && !KcpConnectionState::valid_reliable_packet(&packet)
                        {
                            continue;
                        }
                        if packet.header().is_rst() {
                            tracing::debug!(?conv, "reset packet for conn, but no state");
                            continue;
                        }
                        let mut tmp_fsm = KcpConnectionFSM::listen();
                        let res = tmp_fsm.handle_packet(&packet, &mut out_packet);
                        tracing::trace!(
                            ?conv,
                            ?out_packet,
                            "handle first packet for conn, ret: {:?}",
                            res
                        );
                        if res.is_ok() {
                            let mut conn_state = KcpConnectionState::new(tmp_fsm);
                            conn_state.set_data(packet.payload().to_vec().into());
                            if packet.header().version() == 1 && packet.header().flags() == 1 {
                                conn_state.version = 1;
                                let mut response = out_packet.take().unwrap();
                                conv.fill_packet_header(&mut response);
                                response.mut_header().set_version(1);
                                conn_state.control =
                                    Some(PendingControl::new(response, CONTROL_TIMEOUT));
                                data.control_notify.notify_one();
                            }
                            data.state_map.insert(conv, conn_state);
                        }
                    }

                    drop(state_ref);
                    if let Some(mut out_packet) = out_packet {
                        conv.fill_packet_header(&mut out_packet);
                        if packet.header().version() == 1 && packet.header().flags() != 1 {
                            out_packet.mut_header().set_version(1);
                        }
                        tracing::trace!(?conv, ?out_packet, "sending output packet");
                        if out_packet.header().version() == 1 {
                            // Reliable requests and replies are retained in state.
                            // A stateless reset has no retry obligation and must
                            // not block input when the output queue is saturated.
                            if let Err(e) = output_sender.try_send(out_packet) {
                                tracing::debug!(?e, "send stateless response failed");
                            }
                        } else if let Err(e) = output_sender.send(out_packet).await {
                            tracing::error!(?e, "send output packet failed");
                        }
                    }
                }
            }
            .instrument(tracing::trace_span!("recv_task", id = self.id)),
        );

        // Connection cleanup and control retransmission share one deadline loop.
        let data = self.data.clone();
        let output_sender = self.output_sender.clone();
        self.tasks.spawn(async move {
            let mut next_cleanup = Instant::now();
            loop {
                let now = Instant::now();
                let cleanup = now >= next_cleanup;
                if cleanup {
                    next_cleanup = now + CLEANUP_INTERVAL;
                }
                let mut next = next_cleanup;
                data.state_map.retain(|conn_id, state| {
                    if state.reset {
                        if let Some(until) = state.closed_until {
                            // A reset after FIN may leave acknowledged data for the
                            // application. Keep it, and the record holding its ConnId,
                            // until it is read to EOF or the reader is dropped.
                            let delivering = data
                                .conn_map
                                .remove_if(conn_id, |_, conn| conn.recv_drained())
                                .is_none()
                                && data.conn_map.contains_key(conn_id);
                            if delivering {
                                // The receive task wakes cleanup when it finishes.
                                return true;
                            }
                            next = next.min(until);
                            return now < until;
                        }
                    }
                    let claim_expired = state.claim_deadline.is_some_and(|deadline| {
                        if now < deadline {
                            next = next.min(deadline);
                        }
                        now >= deadline
                    });
                    // A never-claimed stream has no local writes. Otherwise,
                    // reset only after local data and, in reliable mode, FIN
                    // have been acknowledged.
                    let can_reset_discarded = matches!(state.fsm, KcpConnectionFSM::LocalClosed)
                        && (state.version != 1 || state.fin_acked);
                    if !state.reset
                        && (claim_expired || can_reset_discarded)
                        && data
                            .conn_map
                            .remove_if(conn_id, |_, conn| {
                                let unclaimed = claim_expired && !conn.recv_claimed();
                                #[cfg(test)]
                                if unclaimed {
                                    data.run_reset_hook();
                                }
                                unclaimed || (can_reset_discarded && conn.recv_discarded())
                            })
                            .is_some()
                    {
                        state.retain_reset();
                        conn_id.try_send_reset(state.version, &output_sender);
                        return true;
                    }

                    if state.version == 1
                        && !state.reset
                        && state.closed_until.is_none()
                        && data
                            .conn_map
                            .remove_if_mut(conn_id, |_, conn| {
                                conn.abandoned_close_expired(now, &mut next)
                            })
                            .is_some()
                    {
                        // Keep a closed record so late traffic does not
                        // elicit a reset while the peer may still be reading.
                        state.retain_abandoned_close(now);
                        return true;
                    }

                    let closed = state.is_closed()
                        && data
                            .conn_map
                            .get(conn_id)
                            .map(|conn| conn.recv_drained())
                            .unwrap_or(true);
                    let mut remove = false;
                    if state.version == 1 {
                        if closed && state.fin_acked && state.closed_until.is_none() {
                            data.conn_map.remove(conn_id);
                            state.closed_until = Some(now + CLOSE_RETENTION);
                        }
                        if let Some(until) = state.closed_until {
                            remove = now >= until;
                            next = next.min(until);
                        } else if cleanup && state.is_pong_timeout() {
                            state.reset = true;
                        }
                        if !remove && !state.reset {
                            next = next.min(state.poll_control(*conn_id, &output_sender, now));
                        }
                        remove |= state.reset;
                    } else if cleanup {
                        remove = closed || state.is_pong_timeout();
                    }
                    if remove {
                        state.notify.notify_one();
                        // Keep state -> connection lock order and prevent ID reuse
                        // until its old data object has also been removed.
                        if let Some((_, conn)) = data.conn_map.remove(conn_id) {
                            if state.reset || !closed {
                                conn.close_recv(true);
                            }
                            // A liveness or control timeout can end an abandoned
                            // close first. Keep the same protection from late packets.
                            if state.reset && conn.abandoned_close_deadline.is_some() {
                                state.retain_abandoned_close(now);
                                return true;
                            }
                        }
                    }
                    !remove
                });
                if cleanup {
                    data.state_map.shrink_to_fit();
                    data.conn_map.shrink_to_fit();
                }
                select! {
                    _ = tokio::time::sleep_until(next) => {}
                    _ = data.control_notify.notified() => {}
                }
            }
        });

        // conn ping task
        let data = self.data.clone();
        let output_sender = self.output_sender.clone();
        self.tasks.spawn(async move {
            loop {
                let packets = data
                    .state_map
                    .iter()
                    .filter_map(|item| {
                        let (conn_id, state) = item.pair();
                        // Before the handshake completes, a ping can overtake
                        // SYN and make the peer reset an unknown connection.
                        if !matches!(
                            state.fsm,
                            KcpConnectionFSM::Established
                                | KcpConnectionFSM::LocalClosed
                                | KcpConnectionFSM::PeerClosed
                        ) {
                            return None;
                        }
                        let mut out_packet = KcpPacket::new(0);
                        conn_id.fill_packet_header(&mut out_packet);
                        out_packet
                            .mut_header()
                            .set_ping(true)
                            .set_version(state.version);
                        Some(out_packet)
                    })
                    .collect::<Vec<_>>();

                for packet in packets {
                    let ret = output_sender.send(packet).await;
                    if let Err(e) = ret {
                        tracing::error!(?e, "send ping packet failed");
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                }

                tokio::time::sleep(std::time::Duration::from_secs(10)).await;
            }
        });
    }

    fn add_conn(&self, conn_id: ConnId, peer_closed: bool, version: u8) -> Result<(), Error> {
        let mut conn = KcpConnection::new(conn_id)?;
        // A peer may send FIN before the application claims the connection.
        if peer_closed {
            conn.close_recv(false);
        }
        conn.run(
            self.output_sender.clone(),
            version,
            Arc::downgrade(&self.data),
        );

        let data = self.data.clone();
        let close_notifier = conn.send_close_notifier();

        data.conn_map.insert(conn_id, conn);

        let output_sender = self.output_sender.clone();
        let data = Arc::downgrade(&data);
        tokio::spawn(async move {
            close_notifier.notified().await;
            let Some(data) = data.upgrade() else {
                return;
            };
            // v0 has no FIN acknowledgement. Queue its FIN together with the
            // close, so cleanup never resets a stream whose FIN is not queued.
            let permit = if version == 1 {
                None
            } else {
                let Ok(permit) = output_sender.reserve().await else {
                    return;
                };
                Some(permit)
            };
            let mut out_packet = KcpPacket::new(0);
            let Some(mut state) = data.state_map.get_mut(&conn_id) else {
                return;
            };

            if state.reset || state.closed_until.is_some() {
                return;
            }
            // The watcher may run after its connection was removed and the ConnId
            // reused, for example while v0 waits for output capacity.
            if !data
                .conn_map
                .get(&conn_id)
                .is_some_and(|conn| Arc::ptr_eq(&conn.send_close_notifier, &close_notifier))
            {
                return;
            }

            let close_ret = state.fsm.close(&mut out_packet);
            let cur_state = state.fsm;
            if state.version == 1 && !state.reset && state.closed_until.is_none() {
                conn_id.fill_packet_header(&mut out_packet);
                out_packet.mut_header().set_version(1);
                state.control = Some(PendingControl::new(out_packet, CONTROL_TIMEOUT));
                drop(state);
                data.control_notify.notify_one();
                tracing::debug!(?conn_id, ?cur_state, "waiting for FIN acknowledgement");
                return;
            }
            match close_ret {
                Ok(_) => {
                    conn_id.fill_packet_header(&mut out_packet);
                    if let Some(permit) = permit {
                        permit.send(out_packet);
                        // A discarded reader may now be reset.
                        data.control_notify.notify_one();
                    }
                }
                Err(e) => {
                    tracing::error!(?e, ?conn_id, "close connection failed");
                }
            }
            drop(state);

            // A peer FIN may arrive while acknowledged bytes are still waiting
            // for the application. The periodic task removes the connection
            // once its receive task has drained them.

            tracing::debug!(?conn_id, ?cur_state, "connection close watcher done");
        });

        Ok(())
    }

    pub fn output_receiver(&mut self) -> Option<KcpPacketReceiver> {
        self.output_receiver.take()
    }

    pub fn input_sender(&self) -> KcpPakcetSender {
        self.input_sender.clone()
    }

    pub fn input_sender_ref(&self) -> &KcpPakcetSender {
        &self.input_sender
    }

    pub fn conn_sender_receiver(
        &self,
        conn_id: ConnId,
    ) -> Option<(KcpStreamSender, KcpStreamReceiver)> {
        // Serialize the claim with expiry in state -> connection lock order.
        let mut state = self.data.state_map.get_mut(&conn_id)?;
        let mut conn = self.data.conn_map.get_mut(&conn_id)?;
        state.claim_deadline = None;
        Some((conn.send_sender(), conn.recv_receiver()))
    }

    pub(crate) fn conn_recv_state(&self, conn_id: ConnId) -> Option<Arc<KcpRecvState>> {
        Some(self.data.conn_map.get(&conn_id)?.recv_state.clone())
    }

    pub fn conn_data(&self, conn_id: &ConnId) -> Option<Bytes> {
        let state = self.data.state_map.get(conn_id)?;
        Some(state.conn_data.clone())
    }

    #[tracing::instrument(ret)]
    pub async fn connect(
        &self,
        timeout_dur: std::time::Duration,
        src_session_id: u32,
        dst_session_id: u32,
        conn_data: Bytes,
    ) -> Result<ConnId, Error> {
        let mut out_packet = KcpPacket::new_with_payload(&conn_data);
        let fsm = KcpConnectionFSM::connect(&mut out_packet);
        let (conn_id, notify, deadline) = loop {
            let conv_cand = self
                .data
                .cur_conv
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let conn_id = ConnId {
                conv: conv_cand,
                src_session_id,
                dst_session_id,
            };
            if let dashmap::mapref::entry::Entry::Vacant(entry) = self.data.state_map.entry(conn_id)
            {
                let mut state = KcpConnectionState::new(fsm);
                state.set_data(conn_data.clone());
                let notify = state.notify();
                conn_id.fill_packet_header(&mut out_packet);
                out_packet.mut_header().set_version(1);
                state.version = 1;
                state.control = Some(PendingControl::new(out_packet, timeout_dur));
                let deadline = state.control.as_ref().unwrap().deadline;
                entry.insert(state);
                break (conn_id, notify, deadline);
            }
        };
        let mut connecting = Connecting {
            data: &self.data,
            conn_id,
            notify: notify.clone(),
            complete: false,
        };
        self.data.control_notify.notify_one();
        if timeout(timeout_dur, notify.notified()).await.is_err() {
            return Err(Error::ConnectTimeout);
        }

        if Instant::now() >= deadline {
            return Err(Error::ConnectTimeout);
        }

        if let Some(state) = self.data.state_map.get(&conn_id) {
            tracing::debug!(?conn_id, ?state, "connect done, checkin state");
            if state.version > 1 {
                return Err(Error::InvalidProtocolVersion(state.version));
            }
            if matches!(
                state.fsm,
                KcpConnectionFSM::Established | KcpConnectionFSM::PeerClosed
            ) {
                self.add_conn(conn_id, state.is_peer_closed(), state.version)?;
                connecting.complete = true;
                return Ok(conn_id);
            } else {
                drop(state);
            }
            // The connecting guard also cleans up if this future is cancelled.
        }

        return Err(anyhow::anyhow!("connect failed").into());
    }

    pub async fn accept(&self) -> Result<ConnId, Error> {
        let mut conn_receiver = self.new_conn_receiver.lock().await;

        loop {
            // Drain notifications first so the normal path does not scan the map.
            // A full channel can coalesce notifications, but cannot lose the
            // pending connection recorded in the state map.
            let conn_id = match conn_receiver.try_recv() {
                Ok(conn_id) => conn_id,
                Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => {
                    return Err(Error::Shutdown);
                }
                Err(tokio::sync::mpsc::error::TryRecvError::Empty) => {
                    let pending = self
                        .data
                        .state_map
                        .iter()
                        .find_map(|state| state.pending_accept.then_some(*state.key()));
                    if let Some(conn_id) = pending {
                        conn_id
                    } else {
                        conn_receiver.recv().await.ok_or(Error::Shutdown)?
                    }
                }
            };

            let Some(mut state) = self.data.state_map.get_mut(&conn_id) else {
                continue;
            };
            if !state.pending_accept {
                continue;
            }
            state.pending_accept = false;
            if matches!(
                state.fsm,
                KcpConnectionFSM::Established | KcpConnectionFSM::PeerClosed
            ) {
                self.add_conn(conn_id, state.is_peer_closed(), state.version)?;
                if state.version == 1 {
                    state.claim_deadline = Some(Instant::now() + CONTROL_TIMEOUT);
                    self.data.control_notify.notify_one();
                }
                return Ok(conn_id);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use anyhow::Context;
    use tracing::level_filters::LevelFilter;
    use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt, Layer as _};

    use super::*;

    fn _enable_log() {
        let console_layer = tracing_subscriber::fmt::layer()
            .pretty()
            .with_writer(std::io::stderr)
            .with_filter(LevelFilter::TRACE);

        tracing_subscriber::Registry::default()
            .with(console_layer)
            .init();
    }

    async fn prepare_test() -> (KcpEndpoint, KcpEndpoint, JoinSet<()>) {
        let mut client_endpoint = KcpEndpoint::new();
        let mut server_endpoint = KcpEndpoint::new();
        let mut t = JoinSet::new();

        client_endpoint.run().await;
        server_endpoint.run().await;

        let client_input_sender = client_endpoint.input_sender();
        let mut server_output_receiver = server_endpoint.output_receiver().unwrap();
        t.spawn(async move {
            while let Some(packet) = server_output_receiver.recv().await {
                let _ = client_input_sender.send(packet).await;
            }
        });

        let server_input_sender = server_endpoint.input_sender();
        let mut client_output_receiver = client_endpoint.output_receiver().unwrap();
        t.spawn(async move {
            while let Some(packet) = client_output_receiver.recv().await {
                let _ = server_input_sender.send(packet).await;
            }
        });

        (client_endpoint, server_endpoint, t)
    }

    #[tokio::test]
    async fn test_cancelled_connect_releases_state() {
        let mut endpoint = KcpEndpoint::new();
        endpoint.run().await;
        assert!(timeout(
            Duration::from_millis(5),
            endpoint.connect(CONTROL_TIMEOUT, 1, 2, Bytes::new(),)
        )
        .await
        .is_err());
        assert!(endpoint.data.state_map.is_empty());
        assert!(endpoint.data.conn_map.is_empty());
    }

    #[tokio::test]
    async fn test_unknown_close_does_not_block_input_when_output_is_full() {
        let mut endpoint = KcpEndpoint::new();
        endpoint.run().await;
        while endpoint.output_sender.try_send(KcpPacket::new(0)).is_ok() {}
        let mut packet = KcpPacket::new(0);
        packet
            .mut_header()
            .set_conv(1)
            .set_src_session_id(2)
            .set_dst_session_id(3)
            .set_version(1)
            .set_fin(true);
        endpoint.input_sender().send(packet.clone()).await.unwrap();
        packet.mut_header().set_conv(2).set_fin(false).set_syn(true);
        let id = ConnId::from(&packet);
        endpoint.input_sender().send(packet).await.unwrap();
        timeout(Duration::from_millis(100), async {
            while !endpoint.data.state_map.contains_key(&id) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("an unknown FIN must not stall the next handshake");
    }

    #[tokio::test(start_paused = true)]
    async fn test_half_open_deadline_survives_duplicates_and_full_output() {
        for full_output in [false, true] {
            let mut endpoint = KcpEndpoint::new();
            let mut output = endpoint.output_receiver().unwrap();
            endpoint.run().await;
            if full_output {
                while endpoint.output_sender.try_send(KcpPacket::new(0)).is_ok() {}
            }
            let mut syn = KcpPacket::new(0);
            syn.mut_header()
                .set_conv(1)
                .set_src_session_id(2)
                .set_dst_session_id(3)
                .set_syn(true)
                .set_version(1);
            let id = ConnId::from(&syn);
            endpoint.input_sender().send(syn.clone()).await.unwrap();
            tokio::task::yield_now().await;
            assert!(endpoint.data.state_map.contains_key(&id));
            if !full_output {
                let response = output.recv().await.unwrap();
                assert!(KcpConnectionState::is_syn_ack(&response));
            }
            for _ in 0..5 {
                tokio::time::advance(Duration::from_secs(10)).await;
                endpoint.input_sender().send(syn.clone()).await.unwrap();
                tokio::task::yield_now().await;
                assert!(endpoint.data.state_map.contains_key(&id));
            }
            tokio::time::advance(Duration::from_secs(11)).await;
            tokio::task::yield_now().await;
            assert!(!endpoint.data.state_map.contains_key(&id));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn test_fin_timeout_is_read_error_and_releases_state() {
        use crate::stream::KcpStream;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut endpoint = KcpEndpoint::new();
        let mut output = endpoint.output_receiver().unwrap();
        endpoint.run().await;
        let mut syn = KcpPacket::new(0);
        syn.mut_header()
            .set_conv(1)
            .set_src_session_id(2)
            .set_dst_session_id(3)
            .set_syn(true)
            .set_version(1);
        endpoint.input_sender().send(syn.clone()).await.unwrap();
        assert!(output.recv().await.unwrap().header().is_syn());
        syn.mut_header().set_syn(false).set_ack(true).set_data(true);
        endpoint.input_sender().send(syn).await.unwrap();
        let id = endpoint.accept().await.unwrap();
        let mut stream = KcpStream::new(&endpoint, id).unwrap();
        stream.shutdown().await.unwrap();
        loop {
            if output.recv().await.unwrap().header().is_fin() {
                break;
            }
        }
        tokio::time::advance(CONTROL_TIMEOUT + Duration::from_secs(1)).await;
        tokio::task::yield_now().await;
        assert_eq!(
            stream.read(&mut [0]).await.unwrap_err().kind(),
            std::io::ErrorKind::BrokenPipe
        );
        assert!(!endpoint.data.state_map.contains_key(&id));
        assert!(!endpoint.data.conn_map.contains_key(&id));
    }

    #[tokio::test(start_paused = true)]
    async fn test_closed_record_handles_duplicates_and_prevents_id_reuse() {
        use crate::stream::KcpStream;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (client, server, _tasks) = prepare_test().await;
        let id = connect_test_pair(&client, &server).await;
        let mut a = KcpStream::new(&client, id).unwrap();
        let mut b = KcpStream::new(&server, id).unwrap();
        a.shutdown().await.unwrap();
        b.shutdown().await.unwrap();
        a.read_to_end(&mut Vec::new()).await.unwrap();
        b.read_to_end(&mut Vec::new()).await.unwrap();
        timeout(Duration::from_secs(1), async {
            while !client.data.state_map.get(&id).unwrap().fin_acked
                || !server.data.state_map.get(&id).unwrap().fin_acked
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        tokio::time::advance(Duration::from_secs(10)).await;
        tokio::task::yield_now().await;
        let until = client
            .data
            .state_map
            .get(&id)
            .unwrap()
            .closed_until
            .unwrap();
        assert!(!client.data.conn_map.contains_key(&id));
        let mut late = KcpPacket::new(0);
        id.fill_packet_header(&mut late);
        late.mut_header().set_version(1).set_ping(true);
        client.input_sender().send(late.clone()).await.unwrap();
        late.mut_header().set_ping(false).set_fin(true);
        client.input_sender().send(late).await.unwrap();
        tokio::task::yield_now().await;
        assert_eq!(
            client.data.state_map.get(&id).unwrap().closed_until,
            Some(until)
        );
        assert!(!server.data.state_map.get(&id).unwrap().reset);

        client.data.cur_conv.store(id.conv, Ordering::Relaxed);
        let replacement = connect_test_pair(&client, &server).await;
        assert_ne!(replacement, id);
        tokio::time::advance(CLOSE_RETENTION).await;
        tokio::task::yield_now().await;
        assert!(!client.data.state_map.contains_key(&id));
        assert!(!server.data.state_map.contains_key(&id));
        assert!(client.data.state_map.contains_key(&replacement));
    }

    /// Sends more than the server's receive channel holds and closes the
    /// client, then resets the server after its FIN. Returns the server reader
    /// and the request it has not read yet.
    async fn reset_after_fin_with_unread_request(
        client: &KcpEndpoint,
        server: &KcpEndpoint,
        id: ConnId,
    ) -> (crate::stream::KcpStream, Vec<u8>) {
        let reader = crate::stream::KcpStream::new(server, id).unwrap();
        (reader, reset_after_fin(client, server, id).await)
    }

    /// Sends a request larger than the receive channel, closes the client
    /// and resets the server after its FIN. Returns the request.
    async fn reset_after_fin(client: &KcpEndpoint, server: &KcpEndpoint, id: ConnId) -> Vec<u8> {
        use tokio::io::AsyncWriteExt;

        let mut writer = crate::stream::KcpStream::new(client, id).unwrap();
        let request: Vec<u8> = (0..512 * 1024u32).map(|i| (i % 251) as u8).collect();
        for chunk in request.chunks(16 * 1024) {
            writer.write_all(chunk).await.unwrap();
        }
        writer.shutdown().await.unwrap();
        timeout(Duration::from_secs(5), async {
            while !server.data.state_map.get(&id).unwrap().is_peer_closed() {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("server did not receive FIN");

        let mut rst = KcpPacket::new(0);
        id.fill_packet_header(&mut rst);
        rst.mut_header().set_rst(true).set_version(1);
        server.input_sender().send(rst).await.unwrap();
        timeout(Duration::from_secs(1), async {
            while !server.data.state_map.get(&id).unwrap().reset {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("server did not apply the reset");
        request
    }

    async fn wait_reclaimed(endpoint: &KcpEndpoint, id: ConnId) {
        timeout(Duration::from_secs(1), async {
            while endpoint.data.conn_map.contains_key(&id)
                || endpoint.data.state_map.contains_key(&id)
            {
                // Sleep so a paused clock can still reach the timeout.
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("reset connection was not reclaimed");
    }

    #[tokio::test]
    async fn test_abandoned_close_reclaims_connection_under_backpressure() {
        assert_abandoned_close_reclaimed(PeerResponse::Data).await;
    }

    #[tokio::test]
    async fn test_abandoned_close_reclaims_connection_without_a_response() {
        assert_abandoned_close_reclaimed(PeerResponse::None).await;
    }

    #[tokio::test]
    async fn test_abandoned_close_reclaims_connection_after_peer_fin() {
        assert_abandoned_close_reclaimed(PeerResponse::Fin).await;
    }

    #[tokio::test]
    async fn test_half_close_keeps_a_slow_response_while_acks_advance() {
        use crate::stream::KcpStream;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let (client, server, _tasks) = prepare_test().await;
        let id = connect_test_pair(&client, &server).await;
        let mut reader = KcpStream::new(&client, id).unwrap();
        let mut writer = KcpStream::new(&server, id).unwrap();
        reader.shutdown().await.unwrap();
        assert_eq!(writer.read(&mut [0]).await.unwrap(), 0);

        let response = vec![0x5a; 2 * 1024 * 1024];
        for chunk in response.chunks(16 * 1024) {
            writer.write_all(chunk).await.unwrap();
        }
        writer.shutdown().await.unwrap();
        drop(writer);

        let mut received = vec![0; 512 * 1024];
        reader.read_exact(&mut received[..1]).await.unwrap();
        tokio::time::pause();
        tokio::time::advance(CLEANUP_INTERVAL).await;
        tokio::time::sleep(Duration::from_millis(1)).await;
        tokio::time::advance(CONTROL_TIMEOUT / 2).await;
        tokio::time::resume();

        let pending = || server.data.conn_map.get(&id).unwrap().kcp.lock().waitsnd();
        let before = pending();
        timeout(Duration::from_secs(5), async {
            reader.read_exact(&mut received[1..]).await.unwrap();
            while pending() >= before {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("response made no progress");
        assert!(pending() > 0);

        tokio::time::pause();
        tokio::time::advance(CONTROL_TIMEOUT / 2 + Duration::from_secs(1)).await;
        tokio::time::sleep(Duration::from_millis(1)).await;
        tokio::time::resume();
        assert!(server.data.conn_map.contains_key(&id));
        timeout(Duration::from_secs(5), reader.read_to_end(&mut received))
            .await
            .expect("response did not finish")
            .unwrap();
        assert!(received == response);
    }

    enum PeerResponse {
        None,
        Data,
        Fin,
    }

    async fn assert_abandoned_close_reclaimed(peer_response: PeerResponse) {
        use crate::stream::KcpStream;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let (client, server, _tasks) = prepare_test().await;
        let id = connect_test_pair(&client, &server).await;
        let mut stream = KcpStream::new(&client, id).unwrap();
        let (response, request) = server.conn_sender_receiver(id).unwrap();

        // Fill the peer's application queue and KCP window without reading.
        timeout(Duration::from_secs(5), async {
            for _ in 0..128 {
                stream.write_all(&[0x5a; 16 * 1024]).await.unwrap();
            }
            while request.len() < request.max_capacity() {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("request did not fill the peer's receive queue");
        let response = if matches!(peer_response, PeerResponse::Fin) {
            drop(response);
            assert_eq!(
                timeout(Duration::from_secs(1), stream.read(&mut [0]))
                    .await
                    .expect("peer did not send FIN")
                    .unwrap(),
                0
            );
            timeout(Duration::from_secs(1), async {
                while !server.data.state_map.get(&id).unwrap().fin_acked {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            })
            .await
            .expect("peer did not receive FIN_ACK");
            None
        } else {
            Some(response)
        };
        stream.shutdown().await.unwrap();
        drop(stream);
        if matches!(peer_response, PeerResponse::Data) {
            response
                .unwrap()
                .send(BytesMut::from("early response"))
                .await
                .unwrap();
            timeout(Duration::from_secs(1), async {
                while !client.data.conn_map.get(&id).unwrap().recv_discarded() {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            })
            .await
            .expect("response did not reach the dropped reader");
        }

        tokio::time::pause();
        // The cleanup scan can notice the two closed channels even without
        // a failed delivery on the receive side.
        tokio::time::advance(CLEANUP_INTERVAL).await;
        tokio::time::sleep(Duration::from_millis(1)).await;
        let pending = || {
            client
                .data
                .conn_map
                .get(&id)
                .map(|conn| conn.kcp.lock().waitsnd())
        };
        let mut before = pending().unwrap();
        tokio::time::advance(CONTROL_TIMEOUT - CLEANUP_INTERVAL - Duration::from_secs(1)).await;
        tokio::task::yield_now().await;
        assert!(pending().unwrap() > 0);
        assert!(!client.data.state_map.get(&id).unwrap().fin_sent);
        assert!(!server.data.state_map.get(&id).unwrap().reset);

        tokio::time::advance(CLEANUP_INTERVAL + Duration::from_secs(2)).await;
        tokio::time::sleep(Duration::from_millis(1)).await;
        while let Some(remaining) = pending() {
            assert!(remaining < before, "stalled connection was not reclaimed");
            before = remaining;
            tokio::time::advance(CONTROL_TIMEOUT).await;
            tokio::time::sleep(Duration::from_millis(1)).await;
        }

        // Later peer traffic must not turn local cleanup into a wire reset.
        let mut ping = KcpPacket::new(0);
        id.fill_packet_header(&mut ping);
        ping.mut_header().set_ping(true).set_version(1);
        client.input_sender().send(ping).await.unwrap();
        tokio::time::sleep(Duration::from_millis(10)).await;
        assert!(!server.data.state_map.get(&id).unwrap().reset);

        tokio::time::advance(ABANDONED_CLOSE_RETENTION).await;
        wait_reclaimed(&client, id).await;
    }

    #[tokio::test(start_paused = true)]
    async fn test_abandoned_close_reclaims_idle_connection_after_fin_ack() {
        use crate::stream::KcpStream;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let (client, server, _tasks) = prepare_test().await;
        let id = connect_test_pair(&client, &server).await;
        let mut stream = KcpStream::new(&client, id).unwrap();
        let mut peer = KcpStream::new(&server, id).unwrap();
        stream.shutdown().await.unwrap();
        assert_eq!(peer.read(&mut [0]).await.unwrap(), 0);
        timeout(Duration::from_secs(1), async {
            while !client.data.state_map.get(&id).unwrap().fin_acked {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("client did not receive FIN_ACK");
        drop(stream);

        tokio::time::advance(Duration::from_secs(10)).await;
        tokio::task::yield_now().await;
        tokio::time::advance(CONTROL_TIMEOUT).await;
        tokio::time::sleep(Duration::from_millis(1)).await;
        assert!(!client.data.conn_map.contains_key(&id));
    }

    #[tokio::test(start_paused = true)]
    async fn test_abandoned_close_keeps_silent_record_after_pong_timeout() {
        use crate::stream::KcpStream;

        let (client, server, mut tasks) = prepare_test().await;
        let id = connect_test_pair(&client, &server).await;
        let stream = KcpStream::new(&client, id).unwrap();
        let _peer = KcpStream::new(&server, id).unwrap();
        tasks.shutdown().await;
        drop(stream);

        client.data.state_map.get_mut(&id).unwrap().last_pong =
            std::time::Instant::now() - CONTROL_TIMEOUT - Duration::from_secs(1);
        tokio::time::advance(CLEANUP_INTERVAL).await;
        tokio::time::sleep(Duration::from_millis(1)).await;
        assert!(!client.data.conn_map.contains_key(&id));

        tokio::time::advance(CLOSE_RETENTION).await;
        let state = client.data.state_map.get(&id).unwrap();
        assert!(state.is_closed());
        assert!(!state.reset);
        drop(state);

        // Model the second state lookup for a ping that passed the input
        // check before the connection closed.
        let mut ping = KcpPacket::new(0);
        id.fill_packet_header(&mut ping);
        ping.mut_header().set_ping(true).set_version(1);
        let (output, mut received) = tokio::sync::mpsc::channel(1);
        assert!(KcpEndpoint::try_handle_pingpong(&client.data, &ping, &output).await);
        assert!(received.try_recv().is_err());

        tokio::time::advance(CLEANUP_INTERVAL).await;
        wait_reclaimed(&client, id).await;
    }

    #[tokio::test(start_paused = true)]
    async fn test_accepted_connection_expires_when_never_claimed() {
        use crate::stream::KcpStream;
        use tokio::io::AsyncWriteExt;

        let (client, server, _tasks) = prepare_test().await;
        let id = connect_test_pair(&client, &server).await;
        let mut request = KcpStream::new(&client, id).unwrap();
        request.write_all(b"unclaimed request").await.unwrap();
        *server.data.reset_hook.lock() = Some(Box::new(move |data| {
            // A claim cannot take the channels while expiry removes them.
            assert!(data.conn_map.try_get_mut(&id).is_locked());
        }));

        tokio::time::advance(CONTROL_TIMEOUT - Duration::from_secs(1)).await;
        tokio::task::yield_now().await;
        assert!(server.data.conn_map.contains_key(&id));
        tokio::time::advance(Duration::from_secs(2)).await;
        timeout(Duration::from_secs(1), async {
            while server.data.conn_map.contains_key(&id) || client.data.conn_map.contains_key(&id) {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("unclaimed connection did not release both endpoints");

        assert!(server.data.reset_hook.lock().is_none());
        assert!(KcpStream::new(&server, id).is_none());
        assert_eq!(
            request.write_all(b"late request").await.unwrap_err().kind(),
            std::io::ErrorKind::BrokenPipe
        );
        tokio::time::advance(CLOSE_RETENTION).await;
        wait_reclaimed(&server, id).await;
    }

    #[tokio::test]
    async fn test_claim_before_expiry_keeps_stream_and_delivers_data() {
        use crate::stream::KcpStream;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let (client, server, _tasks) = prepare_test().await;
        let id = connect_test_pair(&client, &server).await;
        let accepted_at = Instant::now();
        let mut writer = KcpStream::new(&client, id).unwrap();
        let request = vec![0x5a; 200 * 1024];
        timeout(Duration::from_secs(5), async {
            for chunk in request.chunks(1024) {
                writer.write_all(chunk).await.unwrap();
            }
            writer.shutdown().await.unwrap();
            while !server.data.state_map.get(&id).unwrap().is_peer_closed() {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("request and FIN did not reach the unclaimed stream");

        tokio::time::pause();
        tokio::time::advance(CONTROL_TIMEOUT - accepted_at.elapsed() - Duration::from_secs(1))
            .await;
        let mut reader = KcpStream::new(&server, id).unwrap();
        tokio::time::advance(Duration::from_secs(2)).await;
        tokio::task::yield_now().await;
        tokio::time::resume();

        timeout(Duration::from_secs(5), async {
            let mut received = Vec::new();
            reader.read_to_end(&mut received).await.unwrap();
            assert_eq!(received, request);
            reader.write_all(b"response after claim").await.unwrap();
            reader.shutdown().await.unwrap();
            let mut response = Vec::new();
            writer.read_to_end(&mut response).await.unwrap();
            assert_eq!(response, b"response after claim");
        })
        .await
        .expect("claimed stream did not deliver the complete request and response");
    }

    /// A current endpoint connected to a legacy one, which negotiates v0
    /// without FIN acknowledgement. Client output passes a gate, and the
    /// forwarder records the FIN and RST it lets through.
    struct LegacyPeer {
        client: KcpEndpoint,
        _server: kcp_sys_legacy::endpoint::KcpEndpoint,
        peer: kcp_sys_legacy::stream::KcpStream,
        id: ConnId,
        gate: Arc<tokio::sync::Semaphore>,
        wire: Arc<Mutex<Vec<&'static str>>>,
        _tasks: JoinSet<()>,
    }

    impl LegacyPeer {
        /// Returns the pair and a client stream whose request was acknowledged.
        async fn connect() -> (Self, crate::stream::KcpStream) {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};

            let mut client = KcpEndpoint::new();
            let mut server = kcp_sys_legacy::endpoint::KcpEndpoint::new();
            client.run().await;
            server.run().await;
            let gate = Arc::new(tokio::sync::Semaphore::new(1));
            let wire = Arc::new(Mutex::new(Vec::new()));
            let mut tasks = JoinSet::new();
            let mut output = client.output_receiver().unwrap();
            let server_input = server.input_sender();
            let (forward_gate, log) = (gate.clone(), wire.clone());
            tasks.spawn(async move {
                while let Some(packet) = output.recv().await {
                    let _open = forward_gate.acquire().await.unwrap();
                    let header = packet.header();
                    // Filler packets only occupy the output queue.
                    if header.src_session_id() == 0 {
                        continue;
                    }
                    if header.is_fin() {
                        log.lock().push("FIN");
                    }
                    if header.is_rst() {
                        log.lock().push("RST");
                    }
                    if server_input.send(packet.inner().into()).await.is_err() {
                        return;
                    }
                }
            });
            let mut server_output = server.output_receiver().unwrap();
            let client_input = client.input_sender();
            tasks.spawn(async move {
                while let Some(packet) = server_output.recv().await {
                    if client_input.send(packet.inner().into()).await.is_err() {
                        return;
                    }
                }
            });

            let (id, accepted) = tokio::join!(
                client.connect(Duration::from_secs(1), 1, 2, Bytes::new()),
                server.accept()
            );
            let id = id.unwrap();
            assert_eq!(client.data.state_map.get(&id).unwrap().version, 0);
            let mut stream = crate::stream::KcpStream::new(&client, id).unwrap();
            let mut peer =
                kcp_sys_legacy::stream::KcpStream::new(&server, accepted.unwrap()).unwrap();
            stream.write_all(b"request").await.unwrap();
            timeout(Duration::from_secs(1), async {
                peer.read_exact(&mut [0; 7]).await.unwrap();
                while client.data.conn_map.get(&id).unwrap().kcp.lock().waitsnd() > 0 {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            })
            .await
            .expect("request was not acknowledged");
            let pair = Self {
                client,
                _server: server,
                peer,
                id,
                gate,
                wire,
                _tasks: tasks,
            };
            (pair, stream)
        }

        /// Drops `stream` while the output queue is full, so its FIN waits
        /// until the returned gate permit is released.
        async fn close_with_full_output(
            &self,
            stream: crate::stream::KcpStream,
        ) -> tokio::sync::OwnedSemaphorePermit {
            let closed_gate = self.gate.clone().acquire_owned().await.unwrap();
            // The forwarder may still take one packet before it waits at the gate.
            for _ in 0..2 {
                while self
                    .client
                    .output_sender
                    .try_send(KcpPacket::new(0))
                    .is_ok()
                {}
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            drop(stream);
            tokio::time::sleep(Duration::from_millis(20)).await;
            closed_gate
        }
    }

    #[tokio::test]
    async fn test_legacy_discard_reset_follows_queued_fin() {
        use tokio::io::AsyncWriteExt;
        let (mut pair, stream) = LegacyPeer::connect().await;
        let (client, id) = (&pair.client, pair.id);
        let closed_gate = pair.close_with_full_output(stream).await;

        // The response reaches the dropped reader and wakes cleanup.
        pair.peer.write_all(b"response").await.unwrap();
        timeout(Duration::from_secs(1), async {
            while client
                .data
                .conn_map
                .get(&id)
                .is_some_and(|conn| !conn.recv_drained())
            {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("response did not reach the dropped reader");
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(
            !client.data.state_map.get(&id).unwrap().reset,
            "reset while FIN was not queued"
        );

        // Periodic cleanup runs every 10 s, so the reset must follow the FIN
        // without another wakeup.
        drop(closed_gate);
        timeout(Duration::from_secs(1), async {
            while !pair.wire.lock().contains(&"RST") {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("abandoned response was not reset promptly");
        assert_eq!(pair.wire.lock()[..2], ["FIN", "RST"]);
    }

    #[tokio::test]
    async fn test_legacy_fin_is_dropped_after_a_peer_reset() {
        let (pair, stream) = LegacyPeer::connect().await;
        let (client, id) = (&pair.client, pair.id);
        let closed_gate = pair.close_with_full_output(stream).await;

        // The peer aborts while the FIN waits for output capacity.
        let mut rst = KcpPacket::new(0);
        id.fill_packet_header(&mut rst);
        rst.mut_header().set_rst(true);
        client.input_sender().send(rst).await.unwrap();
        timeout(Duration::from_secs(1), async {
            while !client.data.state_map.get(&id).unwrap().reset {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("peer reset was not applied");

        drop(closed_gate);
        let output = &client.output_sender;
        timeout(Duration::from_secs(1), async {
            while output.capacity() < output.max_capacity() {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("output queue did not drain");
        assert!(!pair.wire.lock().contains(&"FIN"), "FIN sent after reset");
    }

    #[tokio::test]
    async fn test_reset_after_fin_keeps_unread_data_past_retention() {
        use tokio::io::AsyncReadExt;
        let (client, server, _tasks) = prepare_test().await;
        let id = connect_test_pair(&client, &server).await;
        let (mut reader, request) = reset_after_fin_with_unread_request(&client, &server, id).await;

        // The application has not read yet, so KCP still holds part of the request.
        tokio::time::pause();
        tokio::time::advance(CLOSE_RETENTION + Duration::from_secs(10)).await;
        tokio::task::yield_now().await;
        assert!(server.data.conn_map.contains_key(&id));

        let mut received = Vec::new();
        reader.read_to_end(&mut received).await.unwrap();
        assert!(received == request, "received {} bytes", received.len());
        wait_reclaimed(&server, id).await;
    }

    #[tokio::test]
    async fn test_reset_after_fin_keeps_eof_when_drained_at_expiry() {
        use tokio::io::AsyncReadExt;
        let (client, server, _tasks) = prepare_test().await;
        let id = connect_test_pair(&client, &server).await;
        let (mut reader, request) = reset_after_fin_with_unread_request(&client, &server, id).await;

        let mut received = vec![0; request.len()];
        reader.read_exact(&mut received).await.unwrap();
        assert!(received == request);
        tokio::time::pause();
        tokio::time::advance(CLOSE_RETENTION).await;
        tokio::task::yield_now().await;
        assert_eq!(reader.read(&mut [0; 1]).await.unwrap(), 0);
        wait_reclaimed(&server, id).await;
    }

    #[tokio::test]
    async fn test_reset_after_fin_reclaims_a_dropped_reader() {
        let (client, server, _tasks) = prepare_test().await;
        let id = connect_test_pair(&client, &server).await;
        let (reader, _) = reset_after_fin_with_unread_request(&client, &server, id).await;

        drop(reader);
        tokio::time::pause();
        tokio::time::advance(CLOSE_RETENTION).await;
        wait_reclaimed(&server, id).await;
    }

    #[tokio::test]
    async fn test_reset_after_fin_aborts_an_unclaimed_connection() {
        let (client, server, _tasks) = prepare_test().await;
        let id = connect_test_pair(&client, &server).await;
        // Accepted, but the application never claims the stream.
        reset_after_fin(&client, &server, id).await;
        assert!(
            !server.data.conn_map.contains_key(&id),
            "unclaimed connection kept after reset"
        );

        tokio::time::pause();
        tokio::time::advance(CLOSE_RETENTION).await;
        wait_reclaimed(&server, id).await;
        assert!(crate::stream::KcpStream::new(&server, id).is_none());
    }

    #[tokio::test]
    async fn test_reset_decides_before_a_concurrent_claim() {
        let (client, server, _tasks) = prepare_test().await;
        let id = connect_test_pair(&client, &server).await;
        // The application claims the receive channel, as KcpStream::new does,
        // while the reset decides whether to keep the connection.
        let claimed = Arc::new(Mutex::new(None));
        let slot = claimed.clone();
        *server.data.reset_hook.lock() = Some(Box::new(move |data: &KcpEndpointData| {
            if let dashmap::try_result::TryResult::Present(mut conn) =
                data.conn_map.try_get_mut(&id)
            {
                *slot.lock() = Some(conn.recv_receiver());
            }
        }));
        let request = reset_after_fin(&client, &server, id).await;
        assert!(
            server.data.reset_hook.lock().is_none(),
            "reset hook did not run"
        );

        let receiver = claimed.lock().take();
        match receiver {
            // A claim that wins the lock must still receive the whole request.
            Some(mut receiver) => {
                let mut received = Vec::new();
                timeout(Duration::from_secs(5), async {
                    while let Some(chunk) = receiver.recv().await {
                        received.extend_from_slice(&chunk);
                    }
                })
                .await
                .expect("claimed stream stalled");
                assert!(
                    received == request,
                    "claimed stream lost data: {} of {} bytes",
                    received.len(),
                    request.len()
                );
            }
            // A reset that wins the lock aborts the unclaimed connection.
            None => assert!(crate::stream::KcpStream::new(&server, id).is_none()),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn test_close_watcher_ignores_a_replaced_connection() {
        let (client, server, _tasks) = prepare_test().await;
        let id = connect_test_pair(&client, &server).await;
        // Cleanup drops a removed connection, which wakes its close watcher.
        // Holding the object models a watcher that runs only after the
        // ConnId has been reused.
        let (_, old) = server.data.conn_map.remove(&id).unwrap();
        let old_watcher = old.send_close_notifier();
        for endpoint in [&client, &server] {
            let mut rst = KcpPacket::new(0);
            id.fill_packet_header(&mut rst);
            rst.mut_header().set_rst(true).set_version(1);
            endpoint.input_sender().send(rst).await.unwrap();
        }
        wait_reclaimed(&server, id).await;
        timeout(Duration::from_secs(1), async {
            while !client.data.state_map.get(&id).unwrap().reset {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("client did not apply the reset");
        tokio::time::advance(CLOSE_RETENTION).await;
        wait_reclaimed(&client, id).await;

        client.data.cur_conv.store(id.conv, Ordering::Relaxed);
        assert_eq!(connect_test_pair(&client, &server).await, id);
        drop(old);
        timeout(Duration::from_secs(1), async {
            // The watcher and the aborted sender hold the other references.
            while Arc::strong_count(&old_watcher) > 1 {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("old close watcher did not finish");
        tokio::time::sleep(Duration::from_millis(50)).await;

        let state = server.data.state_map.get(&id).unwrap();
        assert!(state.is_established(), "old watcher closed {:?}", state.fsm);
        assert!(client.data.state_map.get(&id).unwrap().is_established());
    }

    #[tokio::test]
    async fn test_kcp_connect_and_close() {
        let mut p = KcpPacket::new(0);
        let _ = p.mut_header().conv();

        let (client_endpoint, server_endpoint, t) = prepare_test().await;

        let (connect_ret, accept_ret) = tokio::join!(
            client_endpoint.connect(std::time::Duration::from_secs(1), 1, 3, Bytes::from("conn")),
            server_endpoint.accept()
        );

        assert_eq!(*connect_ret.as_ref().unwrap(), accept_ret.unwrap());

        let conv = connect_ret.unwrap();

        let client_conn_data = client_endpoint.conn_data(&conv).unwrap();
        assert_eq!("conn", String::from_utf8_lossy(&client_conn_data));

        let server_conn_data = server_endpoint.conn_data(&conv).unwrap();
        assert_eq!("conn", String::from_utf8_lossy(&server_conn_data));

        let (client_sender, mut client_receiver) =
            client_endpoint.conn_sender_receiver(conv).unwrap();
        let (server_sender, mut server_receiver) =
            server_endpoint.conn_sender_receiver(conv).unwrap();

        client_sender.send(BytesMut::from("hello")).await.unwrap();
        let data = server_receiver.recv().await.unwrap();
        assert_eq!("hello", String::from_utf8_lossy(&data));

        server_sender.send(BytesMut::from("world")).await.unwrap();
        let data = client_receiver.recv().await.unwrap();
        assert_eq!("world", String::from_utf8_lossy(&data));

        // test half close
        drop(client_sender);
        assert!(server_receiver.recv().await.is_none());
        // server can still send data
        server_sender.send(BytesMut::from("world")).await.unwrap();
        let data = client_receiver.recv().await.unwrap();
        assert_eq!("world", String::from_utf8_lossy(&data));

        // full close
        drop(server_sender);
        assert!(client_receiver.recv().await.is_none());

        drop(client_endpoint);
        drop(server_endpoint);

        t.join_all().await;
    }

    async fn connect_test_pair(client: &KcpEndpoint, server: &KcpEndpoint) -> ConnId {
        let (connected, accepted) = timeout(std::time::Duration::from_secs(5), async {
            tokio::try_join!(
                async {
                    client
                        .connect(std::time::Duration::from_secs(1), 1, 2, Bytes::new())
                        .await
                        .context("client handshake failed")
                },
                async { server.accept().await.context("server accept failed") },
            )
        })
        .await
        .expect("test handshake stalled before data transfer")
        .expect("test handshake failed");
        assert_eq!(accepted, connected);
        connected
    }

    #[tokio::test]
    async fn test_accept_after_burst_exceeds_notification_capacity() {
        let (client, server, _tasks) = prepare_test().await;
        let mut connected = std::collections::HashSet::new();
        for _ in 0..32 {
            connected.insert(
                client
                    .connect(std::time::Duration::from_secs(1), 1, 2, Bytes::new())
                    .await
                    .unwrap(),
            );
        }
        timeout(std::time::Duration::from_secs(1), async {
            while server
                .data
                .state_map
                .iter()
                .filter(|state| state.is_established())
                .count()
                != 32
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        for _ in 0..32 {
            let id = timeout(std::time::Duration::from_secs(1), server.accept())
                .await
                .expect("established connection lost by accept")
                .unwrap();
            assert!(connected.remove(&id), "connection accepted twice");
        }
        assert!(connected.is_empty());
        assert!(
            timeout(std::time::Duration::from_millis(20), client.accept())
                .await
                .is_err()
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_stream_half_close_drains_buffered_data_and_response() {
        use crate::stream::KcpStream;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (client, server, _tasks) = prepare_test().await;
        let id = connect_test_pair(&client, &server).await;
        let mut client_stream = KcpStream::new(&client, id).unwrap();
        let mut server_stream = KcpStream::new(&server, id).unwrap();
        timeout(std::time::Duration::from_secs(10), async {
            let expected = vec![42; 200 * 1024];
            for chunk in expected.chunks(1024) {
                client_stream.write_all(chunk).await.unwrap();
            }
            client_stream.shutdown().await.unwrap();
            while !server.data.state_map.get(&id).unwrap().is_peer_closed() {
                tokio::task::yield_now().await;
            }
            let mut request = Vec::new();
            server_stream.read_to_end(&mut request).await.unwrap();
            assert_eq!(request, expected);
            server_stream
                .write_all(b"response after EOF")
                .await
                .unwrap();
            server_stream.shutdown().await.unwrap();
            let mut response = Vec::new();
            client_stream.read_to_end(&mut response).await.unwrap();
            assert_eq!(response, b"response after EOF");
        })
        .await
        .unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_simultaneous_shutdown_drains_both_directions() {
        use crate::stream::KcpStream;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (client, server, _tasks) = prepare_test().await;
        let id = connect_test_pair(&client, &server).await;
        let mut client_stream = KcpStream::new(&client, id).unwrap();
        let mut server_stream = KcpStream::new(&server, id).unwrap();
        timeout(std::time::Duration::from_secs(15), async {
            for _ in 0..200 {
                client_stream.write_all(&[1; 1024]).await.unwrap();
                server_stream.write_all(&[2; 1024]).await.unwrap();
            }
            client_stream.shutdown().await.unwrap();
            server_stream.shutdown().await.unwrap();
            while !client.data.state_map.get(&id).unwrap().is_closed()
                || !server.data.state_map.get(&id).unwrap().is_closed()
            {
                tokio::task::yield_now().await;
            }
            // Let periodic cleanup run while both application receive queues
            // are still full and the connection has reached Closed.
            tokio::time::sleep(std::time::Duration::from_secs(11)).await;
            let mut client_response = Vec::new();
            let mut server_request = Vec::new();
            client_stream
                .read_to_end(&mut client_response)
                .await
                .unwrap();
            server_stream
                .read_to_end(&mut server_request)
                .await
                .unwrap();
            assert_eq!(client_response, vec![2; 200 * 1024]);
            assert_eq!(server_request, vec![1; 200 * 1024]);
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn test_half_closed_connection_answers_ping() {
        let (client, server, _tasks) = prepare_test().await;
        let id = connect_test_pair(&client, &server).await;
        let (sender, _receiver) = client.conn_sender_receiver(id).unwrap();
        drop(sender);
        timeout(std::time::Duration::from_secs(1), async {
            while !matches!(
                client.data.state_map.get(&id).unwrap().fsm,
                KcpConnectionFSM::LocalClosed
            ) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let mut ping = KcpPacket::new(0);
        id.fill_packet_header(&mut ping);
        ping.mut_header().set_ping(true).set_version(1);
        let (output, mut received) = tokio::sync::mpsc::channel(1);
        assert!(KcpEndpoint::try_handle_pingpong(&client.data, &ping, &output).await);
        let pong = received.recv().await.unwrap();
        assert!(pong.header().is_pong());
        assert!(!pong.header().is_rst());
    }

    #[tokio::test]
    async fn test_reset_and_endpoint_drop_are_read_errors() {
        use crate::stream::KcpStream;
        use tokio::io::AsyncReadExt;
        for reset in [false, true] {
            let (client, server, _tasks) = prepare_test().await;
            let id = connect_test_pair(&client, &server).await;
            let mut stream = KcpStream::new(&server, id).unwrap();
            let reader =
                tokio::spawn(async move { stream.read(&mut [0; 1]).await.unwrap_err().kind() });
            tokio::task::yield_now().await;
            if reset {
                let mut packet = KcpPacket::new(0);
                id.fill_packet_header(&mut packet);
                packet.mut_header().set_rst(true).set_version(1);
                server.input_sender().send(packet).await.unwrap();
            } else {
                drop(server);
            }
            let error = timeout(std::time::Duration::from_secs(1), reader)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(error, std::io::ErrorKind::BrokenPipe);
        }
    }
    #[tokio::test]
    async fn test_accept_after_empty_request_half_close() {
        use crate::stream::KcpStream;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (client, server, _tasks) = prepare_test().await;
        let id = client
            .connect(std::time::Duration::from_secs(1), 1, 2, Bytes::new())
            .await
            .unwrap();
        let mut client_stream = KcpStream::new(&client, id).unwrap();
        client_stream.shutdown().await.unwrap();
        timeout(std::time::Duration::from_secs(1), async {
            while !server.data.state_map.get(&id).unwrap().is_peer_closed() {
                tokio::task::yield_now().await;
            }
            assert_eq!(server.accept().await.unwrap(), id);
            let mut server_stream = KcpStream::new(&server, id).unwrap();
            assert_eq!(server_stream.read(&mut [0; 1]).await.unwrap(), 0);
            server_stream
                .write_all(b"empty request response")
                .await
                .unwrap();
            server_stream.shutdown().await.unwrap();
            let mut response = Vec::new();
            client_stream.read_to_end(&mut response).await.unwrap();
            assert_eq!(response, b"empty request response");
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn test_connect_after_peer_half_close() {
        use crate::stream::KcpStream;
        use tokio::io::AsyncReadExt;
        let mut client = KcpEndpoint::new();
        client.run().await;
        let mut output = client.output_receiver().unwrap();
        let mut connecting =
            Box::pin(client.connect(std::time::Duration::from_secs(1), 1, 2, Bytes::new()));
        let syn = tokio::select! {
            _ = &mut connecting => panic!("connect completed before SYN-ACK"),
            packet = output.recv() => packet.unwrap(),
        };
        let id = ConnId::from(&syn);
        let mut syn_ack = KcpPacket::new(0);
        id.fill_packet_header(&mut syn_ack);
        syn_ack.mut_header().set_syn(true).set_ack(true);
        let mut fin = KcpPacket::new(0);
        id.fill_packet_header(&mut fin);
        fin.mut_header().set_fin(true);
        client.input_sender().send(syn_ack).await.unwrap();
        client.input_sender().send(fin).await.unwrap();
        timeout(std::time::Duration::from_secs(1), async {
            // Hold the connect future after its handshake notification until
            // FIN has also arrived, modelling an immediately empty response.
            while !client.data.state_map.get(&id).unwrap().is_peer_closed() {
                tokio::task::yield_now().await;
            }
            assert_eq!(connecting.await.unwrap(), id);
            let mut stream = KcpStream::new(&client, id).unwrap();
            assert_eq!(stream.read(&mut [0; 1]).await.unwrap(), 0);
        })
        .await
        .unwrap();
    }
    #[tokio::test]
    async fn test_keepalive_waits_for_completed_handshake() {
        let mut endpoint = KcpEndpoint::new();
        let mut expected = std::collections::HashSet::new();
        for (conv, fsm) in [
            KcpConnectionFSM::Listen,
            KcpConnectionFSM::SynSent,
            KcpConnectionFSM::SynReceived,
            KcpConnectionFSM::Established,
            KcpConnectionFSM::LocalClosed,
            KcpConnectionFSM::PeerClosed,
            KcpConnectionFSM::Closed,
        ]
        .into_iter()
        .enumerate()
        {
            let id = ConnId {
                conv: conv as u32,
                src_session_id: 1,
                dst_session_id: 2,
            };
            if (3..6).contains(&conv) {
                expected.insert(id);
            }
            endpoint
                .data
                .state_map
                .insert(id, KcpConnectionState::new(fsm));
        }
        endpoint.run().await;
        let mut output = endpoint.output_receiver().unwrap();
        while let Ok(Some(packet)) =
            timeout(std::time::Duration::from_millis(50), output.recv()).await
        {
            assert!(packet.header().is_ping());
            assert!(
                expected.remove(&ConnId::from(&packet)),
                "keepalive sent before handshake completed"
            );
        }
        assert!(
            expected.is_empty(),
            "established or half-closed connection lost keepalive"
        );
    }
}
