//! One controller, two hosts.
//!
//! The ESP32-S31's controller does Bluetooth LE and Bluetooth Classic
//! through a single HCI. vkm's Bluetooth LE host (TrouBLE) expects to own
//! that HCI, and knows nothing of Classic. So it is given a [`LePort`] in
//! the controller's place: everything it sends passes through, and of what
//! the controller sends it sees only what is its own. The rest is queued
//! for the Classic host, which talks through a [`ClassicPort`].
//!
//! What goes where is decided by `vkm_classic::route` (which has the
//! reasoning, and the tests). This file is the plumbing around it:
//!
//! * The LE host is the one that reads from the controller - it always
//!   is, for as long as it runs - so Classic packets arrive while it reads.
//! * One command is in flight at a time, whoever sends it, so that the
//!   answer can be given to the right host.

use core::cell::{Cell, RefCell};
use core::convert::Infallible;
use core::future::poll_fn;
use core::task::Poll;

use alloc::boxed::Box;
use bt_hci::transport::{PacketKind, PacketToController, PacketToHost, Transport};
use bt_hci::ReadHciError;
use embassy_futures::select::{select, Either};
use embassy_sync::blocking_mutex::raw::NoopRawMutex;
use embassy_sync::mutex::Mutex;
use embassy_sync::signal::Signal;
use embassy_sync::waitqueue::MultiWakerRegistration;
use embassy_time::{Duration, Instant, Timer};
use embedded_io::ErrorType;
use heapless::Deque;
use vkm_classic::hci::{ev, op};
use vkm_classic::route::{Router, Side, To};

/// The longest packet a controller sends: an ACL packet of 1021 bytes.
pub const MAX_PACKET: usize = 1028;
/// Bytes of packets that can wait for the Classic host.
const QUEUE: usize = 4096;
/// A command that is not answered within this time never will be.
const ANSWER_TIME: Duration = Duration::from_secs(2);

const TAG_ACL: u8 = 0x02;
const TAG_EVENT: u8 = 0x04;
const TAG_LE_RESET: u8 = 0xF0;
const TAG_LE_READY: u8 = 0xF1;

/// What the Classic host is given.
pub enum Received {
    /// An event: code, length, parameters.
    Event(usize),
    /// An ACL data packet with its header.
    Acl(usize),
    /// The LE host has reset the controller.
    LeReset,
    /// The LE host has set the controller up, with this event mask.
    LeReady([u8; 8]),
}

struct Buffers {
    packet: [u8; MAX_PACKET],
    /// A `Number Of Completed Packets` event cut down to the LE host's connections.
    cut: [u8; 259],
}

pub struct Mux<T> {
    inner: T,
    router: RefCell<Router>,
    buffers: Mutex<NoopRawMutex, Buffers>,
    /// Since when a command has been waiting for its answer.
    in_flight: Cell<Option<Instant>>,
    waiting: RefCell<MultiWakerRegistration<4>>,
    le_event_mask: Cell<[u8; 8]>,
    queue: RefCell<Deque<u8, QUEUE>>,
    queued: Signal<NoopRawMutex, ()>,
    /// Packets that did not fit in the queue.
    pub dropped: Cell<u32>,
}

/// Puts `controller` behind a pair of ports. Never freed: both hosts run
/// for as long as the firmware does.
pub fn split<T: Transport>(controller: T) -> (LePort<T>, ClassicPort<T>) {
    let mux: &'static Mux<T> = Box::leak(Box::new(Mux {
        inner: controller,
        router: RefCell::new(Router::new()),
        buffers: Mutex::new(Buffers { packet: [0; MAX_PACKET], cut: [0; 259] }),
        in_flight: Cell::new(None),
        waiting: RefCell::new(MultiWakerRegistration::new()),
        le_event_mask: Cell::new([0; 8]),
        queue: RefCell::new(Deque::new()),
        queued: Signal::new(),
        dropped: Cell::new(0),
    }));
    (LePort(mux), ClassicPort(mux))
}

/// A packet's bytes as they are, without the transport's packet indicator.
struct Raw {
    kind: PacketKind,
    len: usize,
}

fn header_len(kind: PacketKind) -> usize {
    match kind {
        PacketKind::Event => 2,
        PacketKind::Cmd | PacketKind::SyncData => 3,
        PacketKind::AclData | PacketKind::IsoData => 4,
    }
}

fn payload_len(kind: PacketKind, header: &[u8]) -> usize {
    match kind {
        PacketKind::Event => usize::from(header[1]),
        PacketKind::Cmd | PacketKind::SyncData => usize::from(header[2]),
        PacketKind::AclData => usize::from(u16::from_le_bytes([header[2], header[3]])),
        PacketKind::IsoData => usize::from(u16::from_le_bytes([header[2], header[3]]) & 0x3FFF),
    }
}

impl<'a> PacketToHost<'a> for Raw {
    fn read_hci<R: embedded_io::Read>(
        kind: PacketKind,
        data: &mut R,
        buf: &'a mut [u8],
    ) -> Result<Self, ReadHciError<R::Error>> {
        let header = header_len(kind);
        let head = buf.get_mut(..header).ok_or(ReadHciError::BufferTooSmall)?;
        data.read_exact(head)?;
        let len = header + payload_len(kind, head);
        data.read_exact(buf.get_mut(header..len).ok_or(ReadHciError::BufferTooSmall)?)?;
        Ok(Self { kind, len })
    }

    async fn read_hci_async<R: embedded_io_async::Read>(
        kind: PacketKind,
        data: &mut R,
        buf: &'a mut [u8],
    ) -> Result<Self, ReadHciError<R::Error>> {
        let header = header_len(kind);
        let head = buf.get_mut(..header).ok_or(ReadHciError::BufferTooSmall)?;
        data.read_exact(head).await?;
        let len = header + payload_len(kind, head);
        data.read_exact(buf.get_mut(header..len).ok_or(ReadHciError::BufferTooSmall)?).await?;
        Ok(Self { kind, len })
    }
}

/// Bytes that are a whole packet already.
struct RawCommand<'a>(&'a [u8]);
struct RawAcl<'a>(&'a [u8]);

macro_rules! raw_packet {
    ($name:ident, $kind:expr) => {
        impl PacketToController for $name<'_> {
            const KIND: PacketKind = $kind;

            fn size(&self) -> usize {
                self.0.len()
            }

            fn write_hci<W: embedded_io::Write>(&self, mut writer: W) -> Result<(), W::Error> {
                writer.write_all(self.0)
            }

            async fn write_hci_async<W: embedded_io_async::Write>(&self, mut writer: W) -> Result<(), W::Error> {
                writer.write_all(self.0).await
            }
        }
    };
}

raw_packet!(RawCommand, PacketKind::Cmd);
raw_packet!(RawAcl, PacketKind::AclData);

/// Lets the next command go if this one is never sent.
struct Sending<'a, T>(&'a Mux<T>);

impl<T> Drop for Sending<'_, T> {
    fn drop(&mut self) {
        self.0.router.borrow_mut().command_lost();
        self.0.answered();
    }
}

impl<T> Mux<T> {
    /// Waits until no command is in flight, and claims the turn.
    async fn turn(&self) {
        loop {
            let free = poll_fn(|cx| match self.in_flight.get() {
                None => Poll::Ready(()),
                Some(_) => {
                    self.waiting.borrow_mut().register(cx.waker());
                    Poll::Pending
                }
            });
            match select(free, Timer::after(ANSWER_TIME)).await {
                Either::First(()) => break,
                Either::Second(()) => {
                    if self.in_flight.get().is_some_and(|since| since.elapsed() >= ANSWER_TIME) {
                        defmt::warn!("hci: a command was never answered");
                        self.router.borrow_mut().command_lost();
                        self.in_flight.set(None);
                    }
                }
            }
        }
        self.in_flight.set(Some(Instant::now()));
    }

    fn answered(&self) {
        self.in_flight.set(None);
        self.waiting.borrow_mut().wake();
    }

    /// Queues a packet for the Classic host: a tag, the length, the bytes.
    fn queue(&self, tag: u8, bytes: &[u8]) {
        let mut queue = self.queue.borrow_mut();
        if queue.capacity() - queue.len() < 3 + bytes.len() {
            self.dropped.set(self.dropped.get().wrapping_add(1));
            return;
        }
        let len = (bytes.len() as u16).to_le_bytes();
        for byte in [tag, len[0], len[1]].iter().chain(bytes) {
            let _ = queue.push_back(*byte);
        }
        drop(queue);
        self.queued.signal(());
    }

    /// Deals with an event from the controller. Returns what of it the LE
    /// host is to see: nothing, the event, or the cut-down one.
    fn on_event(&self, buffers: &mut Buffers, len: usize) -> Option<bool> {
        let (code, params) = (buffers.packet[0], &buffers.packet[2..len]);
        let verdict = self.router.borrow_mut().event(code, params);
        if verdict.command_done {
            self.answered();
        }
        if verdict.le_reset {
            // What was queued is from before the reset.
            self.queue.borrow_mut().clear();
            self.queue(TAG_LE_RESET, &[]);
        }
        if verdict.le_ready {
            self.queue(TAG_LE_READY, &self.le_event_mask.get());
        }
        match verdict.to {
            To::Le => Some(false),
            To::Classic => {
                self.queue(TAG_EVENT, &buffers.packet[..len]);
                None
            }
            To::Split => {
                let router = self.router.borrow();
                let mut part = [0u8; 66];
                let n = router.completed(params, Side::Classic, &mut part[2..]);
                if n > 0 {
                    part[0] = ev::NUMBER_OF_COMPLETED_PACKETS;
                    part[1] = n as u8;
                    self.queue(TAG_EVENT, &part[..2 + n]);
                }
                let n = router.completed(params, Side::Le, &mut buffers.cut[2..]);
                buffers.cut[0] = ev::NUMBER_OF_COMPLETED_PACKETS;
                buffers.cut[1] = n as u8;
                (n > 0).then_some(true)
            }
        }
    }
}

impl<T: Transport> Mux<T> {
    async fn command<P: PacketToController>(&self, side: Side, opcode: u16, packet: &P) -> Result<(), T::Error> {
        if !Router::is_answered(opcode) {
            return self.inner.write(packet).await;
        }
        self.turn().await;
        let sending = Sending(self);
        self.router.borrow_mut().command_sent(side, opcode);
        self.inner.write(packet).await?;
        // The answer ends the turn now.
        core::mem::forget(sending);
        Ok(())
    }
}

/// The controller as the Bluetooth LE host sees it.
pub struct LePort<T: 'static>(&'static Mux<T>);

impl<T: ErrorType> ErrorType for LePort<T> {
    type Error = T::Error;
}

impl<T> Transport for LePort<T>
where
    T: Transport,
    T::Error: From<ReadHciError<Infallible>>,
{
    async fn read<'a, P: PacketToHost<'a>>(&self, rx: &'a mut [u8]) -> Result<P, Self::Error> {
        let mux = self.0;
        let mut buffers = mux.buffers.lock().await;
        loop {
            let Raw { kind, len } = mux.inner.read(&mut buffers.packet[..]).await?;
            let cut = match kind {
                PacketKind::Event => match mux.on_event(&mut buffers, len) {
                    Some(cut) => cut,
                    None => continue,
                },
                PacketKind::AclData => {
                    let handle = u16::from_le_bytes([buffers.packet[0], buffers.packet[1]]);
                    if mux.router.borrow().acl(handle) == Side::Classic {
                        mux.queue(TAG_ACL, &buffers.packet[..len]);
                        continue;
                    }
                    false
                }
                _ => false,
            };
            let mut bytes = if cut { &buffers.cut[..2 + usize::from(buffers.cut[1])] } else { &buffers.packet[..len] };
            return Ok(P::read_hci_async(kind, &mut bytes, rx).await?);
        }
    }

    async fn write<P: PacketToController>(&self, tx: &P) -> Result<(), Self::Error> {
        let mux = self.0;
        if P::KIND != PacketKind::Cmd {
            return mux.inner.write(tx).await;
        }
        // Which command it is can only be read off its bytes.
        let mut bytes = [0u8; 259];
        let mut writer = &mut bytes[..];
        if tx.size() > writer.len() || tx.write_hci(&mut writer).is_err() {
            return mux.inner.write(tx).await;
        }
        let opcode = u16::from_le_bytes([bytes[0], bytes[1]]);
        if opcode == op::SET_EVENT_MASK {
            // The Classic host adds its events to these.
            let mut mask = [0u8; 8];
            mask.copy_from_slice(&bytes[3..11]);
            mux.le_event_mask.set(mask);
        }
        mux.command(Side::Le, opcode, tx).await
    }
}

/// The controller as the Classic host sees it.
pub struct ClassicPort<T: 'static>(&'static Mux<T>);

impl<T: Transport> ClassicPort<T> {
    /// Sends a command (opcode, length, parameters) once the controller
    /// has answered the one before, of either host.
    pub async fn command(&self, bytes: &[u8]) -> Result<(), T::Error> {
        let opcode = u16::from_le_bytes([bytes[0], bytes[1]]);
        self.0.command(Side::Classic, opcode, &RawCommand(bytes)).await
    }

    /// Sends an ACL data packet, header included.
    pub async fn acl(&self, bytes: &[u8]) -> Result<(), T::Error> {
        self.0.inner.write(&RawAcl(bytes)).await
    }

    /// Waits for the next packet for the Classic host and copies it to `buf`.
    pub async fn receive(&self, buf: &mut [u8; MAX_PACKET]) -> Received {
        loop {
            {
                let mut queue = self.0.queue.borrow_mut();
                if let (Some(tag), Some(l0), Some(l1)) = (queue.pop_front(), queue.pop_front(), queue.pop_front()) {
                    let len = usize::from(u16::from_le_bytes([l0, l1])).min(buf.len());
                    for byte in buf[..len].iter_mut() {
                        *byte = queue.pop_front().unwrap_or(0);
                    }
                    match tag {
                        TAG_EVENT => return Received::Event(len),
                        TAG_ACL => return Received::Acl(len),
                        TAG_LE_RESET => return Received::LeReset,
                        TAG_LE_READY => {
                            let mut mask = [0u8; 8];
                            mask.copy_from_slice(&buf[..8]);
                            return Received::LeReady(mask);
                        }
                        _ => continue,
                    }
                }
            }
            self.0.queued.wait().await;
        }
    }

    /// Packets lost because this host was not keeping up.
    pub fn dropped(&self) -> u32 {
        self.0.dropped.replace(0)
    }
}
