use std::sync::{
    atomic::{AtomicBool, AtomicU32, AtomicU8, Ordering},
    Arc,
};

use anyhow::Context;
use bytes::{Bytes, BytesMut};
use dashmap::DashMap;
use parking_lot::Mutex;
use tokio::{select, sync::Notify, task::JoinSet, time::timeout};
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
}

struct KcpConnectionInner {
    update_notifier: Notify,
    recv_notifier: Notify,
    send_notifier: Notify,

    has_new_input: AtomicBool,
    waiting_new_send_window: AtomicBool,
    recv_done: AtomicBool,
}

struct KcpConnection {
    conn_id: ConnId,
    kcp: Arc<Mutex<Box<Kcp>>>,

    inner: Arc<KcpConnectionInner>,

    send_sender: Option<Sender<BytesMut>>,
    send_receiver: Option<Receiver<BytesMut>>,

    recv_sender: Option<Sender<BytesMut>>,
    recv_receiver: Option<Receiver<BytesMut>>,

    send_close_notifier: Arc<Notify>,
    recv_state: Arc<AtomicU8>,

    tasks: JoinSet<()>,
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
            }),

            send_sender: Some(send_sender),
            send_receiver: Some(send_receiver),

            recv_sender: Some(recv_sender),
            recv_receiver: Some(recv_receiver),

            send_close_notifier: Arc::new(Notify::new()),
            recv_state: Arc::new(AtomicU8::new(RECV_OPEN)),

            tasks: JoinSet::new(),
        })
    }

    pub fn run(&mut self, output_sender: KcpPakcetSender) {
        let conn_id = self.conn_id;
        self.kcp
            .lock()
            .set_output_cb(Box::new(move |conv, data: BytesMut| {
                let mut kcp_packet = KcpPacket::new_with_payload(&data);
                conn_id.fill_packet_header(&mut kcp_packet);
                kcp_packet.mut_header().set_data(true).set_ack(true);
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
        self.tasks.spawn(async move {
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

                if recv_state.load(Ordering::Acquire) != RECV_OPEN {
                    inner.recv_notifier.notify_one();
                }
            }
        });

        // handle packet send
        let kcp = self.kcp.clone();
        let inner = self.inner.clone();
        let mut send_receiver = self.send_receiver.take().unwrap();
        let send_close_notifier = self.send_close_notifier.clone();
        self.tasks.spawn(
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
                    let state = recv_state.load(Ordering::Acquire);
                    let peeksize = kcp.lock().peeksize();
                    if peeksize <= 0 {
                        // FIN is sent only after KCP acknowledges all bytes. Drain
                        // those bytes before publishing EOF to the stream.
                        if state != RECV_OPEN {
                            let _ = recv_state.compare_exchange(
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
                    let send_ret = recv_sender.send(buf.split()).await;
                    if send_ret.is_err() {
                        break;
                    }
                }

                inner.recv_done.store(true, Ordering::Release);
                tracing::debug!(?conn_id, "connection packet recv task done");
            }
            .instrument(tracing::trace_span!("recv_task", conn = ?conn_id)),
        );
    }

    fn handle_input(&mut self, packet: &KcpPacket) -> Result<(), Error> {
        self.kcp.lock().handle_input(packet.payload())?;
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
            self.recv_state.store(RECV_RESET, Ordering::Release);
        } else {
            let _ = self.recv_state.compare_exchange(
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
        }
    }

    fn handle_packet(&mut self, packet: &KcpPacket) -> Result<Option<KcpPacket>, Error> {
        self.notify_pong();
        let mut out_packet = None;
        let old_state = self.fsm;
        let _ = self.fsm.handle_packet(packet, &mut out_packet);
        if old_state != self.fsm {
            self.notify.notify_one();
            return Ok(out_packet);
        }
        Ok(None)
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

    fn set_data(&mut self, data: Bytes) {
        self.conn_data = data;
    }

    fn notify_pong(&mut self) {
        self.last_pong = std::time::Instant::now();
    }

    fn is_pong_timeout(&self) -> bool {
        self.last_pong.elapsed() > std::time::Duration::from_secs(60)
    }
}

struct KcpEndpointData {
    cur_conv: AtomicU32,
    conn_map: DashMap<ConnId, KcpConnection>,
    state_map: DashMap<ConnId, KcpConnectionState>,
}

impl KcpEndpointData {
    fn new() -> Self {
        Self {
            cur_conv: AtomicU32::new(rand::random()),
            conn_map: DashMap::new(),
            state_map: DashMap::new(),
        }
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
            let need_send_pong = data
                .state_map
                .get_mut(&conn_id)
                .map(|x| !x.is_closed())
                .unwrap_or(false);

            let mut out_packet = packet.clone();
            if need_send_pong {
                out_packet.mut_header().set_pong(true);
            } else {
                out_packet.mut_header().set_ping(false);
                out_packet.mut_header().set_rst(true);
            };

            tracing::trace!("sending pong packet: {:?}", out_packet);
            let ret = output_sender.send(out_packet).await;
            if let Err(e) = ret {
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
                        let ret = state.handle_packet(&packet);
                        tracing::trace!(?conv, ?state, "handle packet for conn, ret: {:?}", ret);
                        if let Ok(pkt) = ret {
                            out_packet = pkt;
                        }

                        if was_syn_received && state.is_established() {
                            // The channel is only a notification; retain ownership of
                            // every pending accept even when its capacity is exhausted.
                            state.pending_accept = true;
                            let _ = new_conn_sender.try_send(conv);
                        }

                        if state.is_peer_closed() {
                            tracing::debug!(?conv, "peer half closed, close recv");
                            if let Some(conn) = data.conn_map.get_mut(&conv) {
                                conn.close_recv(packet.header().is_rst())
                            }
                        }

                        if state.is_closed() && packet.header().is_rst() {
                            data.conn_map.remove(&conv);
                        }
                    } else {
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
                            data.state_map.insert(conv, conn_state);
                        }
                    }

                    drop(state_ref);
                    if let Some(mut out_packet) = out_packet {
                        conv.fill_packet_header(&mut out_packet);
                        tracing::trace!(?conv, ?out_packet, "sending output packet");
                        let ret = output_sender.send(out_packet).await;
                        if let Err(e) = ret {
                            tracing::error!(?e, "send output packet failed");
                        }
                    }
                }
            }
            .instrument(tracing::trace_span!("recv_task", id = self.id)),
        );

        // conn clean task
        let data = self.data.clone();
        self.tasks.spawn(async move {
            loop {
                let mut expired = Vec::new();
                data.state_map.retain(|conn_id, state| {
                    let closed = state.is_closed()
                        && data
                            .conn_map
                            .get(conn_id)
                            .map(|conn| conn.recv_drained())
                            .unwrap_or(true);
                    if closed || state.is_pong_timeout() {
                        expired.push(*conn_id);
                        false
                    } else {
                        true
                    }
                });
                for conn_id in expired {
                    data.conn_map.remove(&conn_id);
                }
                data.state_map.shrink_to_fit();
                data.conn_map.shrink_to_fit();
                tokio::time::sleep(std::time::Duration::from_secs(10)).await;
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
                        out_packet.mut_header().set_ping(true);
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

    fn add_conn(&self, conn_id: ConnId, peer_closed: bool) -> Result<(), Error> {
        let mut conn = KcpConnection::new(conn_id)?;
        // A peer may send FIN before the application claims the connection.
        if peer_closed {
            conn.close_recv(false);
        }
        conn.run(self.output_sender.clone());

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
            let mut out_packet = KcpPacket::new(0);
            let Some(mut state) = data.state_map.get_mut(&conn_id) else {
                return;
            };

            let close_ret = state.fsm.close(&mut out_packet);
            let cur_state = state.fsm;
            drop(state);
            match close_ret {
                Ok(_) => {
                    conn_id.fill_packet_header(&mut out_packet);
                    output_sender.send(out_packet).await.unwrap();
                }
                Err(e) => {
                    tracing::error!(?e, ?conn_id, "close connection failed");
                }
            }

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
        let mut conn = self.data.conn_map.get_mut(&conn_id)?;
        Some((conn.send_sender(), conn.recv_receiver()))
    }

    pub(crate) fn conn_recv_state(&self, conn_id: ConnId) -> Option<Arc<AtomicU8>> {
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
        let conn_id = loop {
            let conv_cand = self
                .data
                .cur_conv
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let conn_id = ConnId {
                conv: conv_cand,
                src_session_id,
                dst_session_id,
            };
            if !self.data.state_map.contains_key(&conn_id) {
                break conn_id;
            }
        };

        let fsm = KcpConnectionFSM::connect(&mut out_packet);
        let mut state = KcpConnectionState::new(fsm);
        state.set_data(conn_data);
        let notify = state.notify();
        self.data.state_map.insert(conn_id, state);

        conn_id.fill_packet_header(&mut out_packet);

        tracing::trace!(?conn_id, "connect packet: {:?}", out_packet);
        self.output_sender
            .send(out_packet)
            .await
            .with_context(|| "send connect packet failed")?;

        if timeout(timeout_dur, notify.notified()).await.is_err() {
            self.data.state_map.remove(&conn_id);
            return Err(Error::ConnectTimeout);
        }

        if let Some(state) = self.data.state_map.get(&conn_id) {
            tracing::debug!(?conn_id, ?state, "connect done, checkin state");
            if matches!(
                state.fsm,
                KcpConnectionFSM::Established | KcpConnectionFSM::PeerClosed
            ) {
                self.add_conn(conn_id, state.is_peer_closed())?;
                return Ok(conn_id);
            } else {
                drop(state);
                self.data.state_map.remove(&conn_id);
            }
            // if task aborted, the state map will be cleaned by periodic task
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
                self.add_conn(conn_id, state.is_peer_closed())?;
                return Ok(conn_id);
            }
        }
    }
}

#[cfg(test)]
mod tests {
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
        ping.mut_header().set_ping(true);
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
                packet.mut_header().set_rst(true);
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
