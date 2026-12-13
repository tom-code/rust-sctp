use std::io::Result;
use std::{
    io::{Error, Read, Write},
    pin::Pin,
    sync::atomic::{AtomicUsize, Ordering},
    sync::Mutex,
    task::{Context, Poll},
};

use crate::*;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, RawFd};
use tokio::io::{unix::AsyncFd, AsyncRead, AsyncWrite, Interest, ReadBuf};

/// The default for [`SctpSocketTokio::set_max_message_size`]: 16 MiB, the largest
/// message a Diameter header can describe.
pub const DEFAULT_MAX_MESSAGE_SIZE: usize = 1 << 24;

// What recvmsg_full has read of the current message, which survives a cancelled call.
#[derive(Debug, Default)]
struct FullMessage {
    buf: Vec<u8>,
    // the socket's data_reads after the last read here
    reads: u64,
    // the current message was over the limit, so its remainder is thrown away
    discarding: bool,
}

/// Async SCTP socket.
///
/// `AsyncRead` needs exclusive access, so it has one reader at a time. There is no
/// impl for `&SctpSocketTokio`: tokio keeps one waker per socket for poll-based
/// reads, so a second reader could leave the first asleep with data waiting.
///
/// ```compile_fail,E0277
/// fn needs_read<R: tokio::io::AsyncRead>() {}
/// needs_read::<&sctp::SctpSocketTokio>();
/// ```
///
/// ```
/// fn needs_read<R: tokio::io::AsyncRead>() {}
/// needs_read::<sctp::SctpSocketTokio>();
/// needs_read::<&mut sctp::SctpSocketTokio>();
/// ```
///
/// To read through `&self` or an `Arc`, use [`recvmsg`](Self::recvmsg),
/// [`recvmsg_detailed`](Self::recvmsg_detailed) or
/// [`recvmsg_full`](Self::recvmsg_full). Concurrent callers of those don't lose
/// wakeups, but they can split a message between them when the buffer is smaller
/// than the message.
#[derive(Debug)]
pub struct SctpSocketTokio {
    pub(crate) afd: AsyncFd<SctpSocket>,
    full: Mutex<FullMessage>,
    max_message_size: AtomicUsize,
}

impl AsRawFd for SctpSocketTokio {
    fn as_raw_fd(&self) -> RawFd {
        self.afd.get_ref().as_raw_fd()
    }
}

impl AsFd for SctpSocketTokio {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.afd.get_ref().as_fd()
    }
}

impl AsyncRead for SctpSocketTokio {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf,
    ) -> Poll<Result<()>> {
        self.poll_read_priv(cx, buf)
    }
}

impl AsyncWrite for SctpSocketTokio {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::prelude::v1::Result<usize, std::io::Error>> {
        self.poll_write_priv(cx, buf)
    }

    fn poll_flush(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
    ) -> Poll<std::prelude::v1::Result<(), std::io::Error>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
    ) -> Poll<std::prelude::v1::Result<(), std::io::Error>> {
        self.afd.get_ref().shutdown(std::net::Shutdown::Write)?;
        Poll::Ready(Ok(()))
    }
}

impl SctpSocketTokio {
    fn from_socket(sock: SctpSocket, max_message_size: usize) -> Result<Self> {
        sock.set_noblock()?;
        Ok(Self {
            afd: AsyncFd::new(sock)?,
            full: Mutex::default(),
            max_message_size: AtomicUsize::new(max_message_size),
        })
    }
    pub fn new() -> Result<Self> {
        Self::from_socket(SctpSocket::new()?, DEFAULT_MAX_MESSAGE_SIZE)
    }
    pub fn new6() -> Result<Self> {
        Self::from_socket(SctpSocket::new6()?, DEFAULT_MAX_MESSAGE_SIZE)
    }

    pub fn bind(&self, address: std::net::SocketAddr) -> Result<()> {
        self.afd.get_ref().bind(address)
    }
    pub fn bindx(&self, addresses: &[std::net::SocketAddr]) -> Result<()> {
        self.afd.get_ref().bindx(addresses)
    }

    /// Connects to `address` and returns the connected socket.
    ///
    /// The socket is consumed: if the connect fails or the future is dropped, the
    /// socket is closed, and a retry needs a new one. tokio can't reset the
    /// write-closed readiness a failed connect leaves on a socket.
    pub async fn connect(self, address: std::net::SocketAddr) -> Result<Self> {
        if let Err(e) = self.afd.get_ref().connect(address) {
            if e.raw_os_error() != Some(libc::EINPROGRESS) {
                return Err(e);
            }
        }
        self.wait_connected().await?;
        Ok(self)
    }

    /// Connects to a peer with several addresses and returns the connected socket.
    /// The socket is consumed, see [`SctpSocketTokio::connect`].
    pub async fn connectx(self, addresses: &[std::net::SocketAddr]) -> Result<Self> {
        if let Err(e) = self.afd.get_ref().connectx(addresses) {
            if e.raw_os_error() != Some(libc::EINPROGRESS) {
                return Err(e);
            }
        }
        self.wait_connected().await?;
        Ok(self)
    }

    async fn wait_connected(&self) -> Result<()> {
        loop {
            // A failed connect can report EPOLLERR|EPOLLIN when an event is queued
            // (e.g. SCTP_ASSOC_CHANGE), which writable() alone would never see.
            let mut guard = self.afd.ready(Interest::WRITABLE | Interest::ERROR).await?;
            if let Some(e) = self.afd.get_ref().take_error()? {
                return Err(e);
            }
            match self.afd.get_ref().getpeername() {
                Ok(_) => return Ok(()),
                Err(e) if e.raw_os_error() == Some(libc::ENOTCONN) => {
                    // closed readiness can't be cleared, so waiting again would spin
                    if guard.ready().is_write_closed() {
                        return Err(e);
                    }
                    guard.clear_ready();
                }
                Err(e) => return Err(e),
            }
        }
    }
    /// Sends the selected kernel events to `tx`. See [`SctpSocket::subscribe`];
    /// call it before the socket is shared, and on each accepted socket.
    pub fn subscribe(
        &mut self,
        events: Events,
        tx: tokio::sync::mpsc::Sender<Notification>,
    ) -> Result<()> {
        self.afd.get_mut().subscribe(events, tx)
    }
    /// How many notifications were lost because the channel was full.
    pub fn dropped_notifications(&self) -> u64 {
        self.afd.get_ref().dropped_notifications()
    }

    /// Sends one message; `info.snd_ppid` is in host order. Errors are returned
    /// as is and leave the association alone; the kernel reports its state on
    /// later calls.
    pub async fn sendmsg(&self, data: &[u8], info: &SndInfo) -> Result<usize> {
        loop {
            let mut guard = self.afd.writable().await?;
            let res = self.afd.get_ref().sendmsg(data, info);
            if let Err(e) = &res {
                if e.raw_os_error().is_some_and(|f| f == libc::EWOULDBLOCK) {
                    guard.clear_ready();
                    continue;
                }
            }
            break res;
        }
    }

    pub async fn sendmsg_def(&self, data: &[u8]) -> Result<usize> {
        let info = SndInfo {
            snd_ppid: self.afd.get_ref().ppid,
            ..Default::default()
        };
        self.sendmsg(data, &info).await
    }

    /// Receives user data. Takes `&self`, so it needs no split; see
    /// [`SctpSocketTokio`] for what concurrent readers can see.
    pub async fn recvmsg(&self, data: &mut [u8]) -> Result<usize> {
        loop {
            let mut guard = self.afd.readable().await?;
            let res = self.afd.get_ref().recvmsg(data);
            if let Err(e) = &res {
                if e.raw_os_error().is_some_and(|f| f == libc::EWOULDBLOCK) {
                    guard.clear_ready();
                    continue;
                }
            }
            break res;
        }
    }
    /// Sets the largest message `recvmsg_full` accepts, by default
    /// [`DEFAULT_MAX_MESSAGE_SIZE`]. An accepted socket gets the listener's value.
    pub fn set_max_message_size(&self, size: usize) {
        self.max_message_size.store(size, Ordering::Relaxed);
    }

    /// Receives one complete SCTP message into `msg`, reading until MSG_EOR.
    /// Returns the message length, or 0 when the peer has shut down. Whatever `msg`
    /// held is replaced, and reusing one `Vec` avoids allocations.
    ///
    /// Cancel safe: the socket keeps a partial message, so after the future is
    /// dropped the next call continues it, with any `Vec`.
    ///
    /// A message over [`SctpSocketTokio::set_max_message_size`] fails with
    /// `InvalidData`, and the socket holds no more than that limit of it. The next
    /// call throws away the rest and returns the following message.
    ///
    /// If another receive method reads part of a message, this returns only what is
    /// left of it after that read. Use one reader at a time.
    pub async fn recvmsg_full(&self, msg: &mut Vec<u8>) -> Result<usize> {
        const MIN_READ: usize = 4096;
        msg.clear();
        loop {
            let mut guard = self.afd.readable().await?;
            let sock = self.afd.get_ref();
            // never held across an await, and only covers a non-blocking read
            let mut full = self.full.lock().unwrap_or_else(|e| e.into_inner());
            if !sock.in_partial_message() || full.reads != sock.data_reads() {
                full.buf.clear();
                full.discarding = false;
            }
            let limit = self.max_message_size.load(Ordering::Relaxed);
            let start = full.buf.len();
            if start > limit {
                // the limit was lowered during this message
                return Self::over_limit(&mut full, limit, false);
            }
            // one byte over the limit tells that the message doesn't fit
            let room = limit.saturating_add(1) - start;
            let want = room.min(MIN_READ.max(start));
            if full.buf.capacity() - start < want {
                full.buf.reserve_exact(want);
            }
            full.buf.resize(start + want, 0);
            match sock.recvmsg_eor(&mut full.buf[start..]) {
                Ok((n, eor)) => {
                    full.buf.truncate(start + n);
                    full.reads = sock.data_reads();
                    if n == 0 {
                        if start == 0 {
                            full.discarding = false;
                            return Ok(0);
                        }
                        return Err(Error::new(
                            std::io::ErrorKind::UnexpectedEof,
                            "connection closed mid-message",
                        ));
                    }
                    if full.discarding {
                        full.buf.clear();
                        full.discarding = !eor;
                    } else if full.buf.len() > limit {
                        return Self::over_limit(&mut full, limit, eor);
                    } else if eor {
                        std::mem::swap(&mut full.buf, msg);
                        full.buf.clear();
                        return Ok(msg.len());
                    }
                }
                Err(e) => {
                    full.buf.truncate(start);
                    if e.raw_os_error() != Some(libc::EWOULDBLOCK) {
                        return Err(e);
                    }
                    guard.clear_ready();
                }
            }
        }
    }

    fn over_limit(full: &mut FullMessage, limit: usize, eor: bool) -> Result<usize> {
        full.buf.clear();
        full.discarding = !eor;
        Err(Error::new(
            std::io::ErrorKind::InvalidData,
            format!("message larger than the limit of {limit} bytes"),
        ))
    }
    /// Receives user data and reports its stream, PPID and so on. See
    /// [`SctpSocket::recvmsg_detailed`].
    pub async fn recvmsg_detailed(&self, data: &mut [u8]) -> Result<RecvInfo> {
        loop {
            let mut guard = self.afd.readable().await?;
            match self.afd.get_ref().recvmsg_detailed_once(data) {
                Ok(Some(info)) => return Ok(info),
                // notification consumed; more data may already be queued, so keep readiness
                Ok(None) => continue,
                Err(e) if e.raw_os_error() == Some(libc::EWOULDBLOCK) => guard.clear_ready(),
                Err(e) => return Err(e),
            }
        }
    }
    pub async fn accept(&self) -> Result<SctpSocketTokio> {
        loop {
            let ret = self.afd.get_ref().accept();
            match ret {
                Ok(new) => {
                    let limit = self.max_message_size.load(Ordering::Relaxed);
                    return Self::from_socket(new, limit);
                }
                Err(e) => match e.raw_os_error() {
                    Some(libc::EWOULDBLOCK) => {
                        self.afd.readable().await?.clear_ready();
                    }
                    _ => return Err(e),
                },
            };
        }
    }
    pub fn listen(&self, backlog: i32) -> Result<()> {
        self.afd.get_ref().listen(backlog)
    }
    pub fn set_init(&self, info: Init) -> Result<()> {
        self.afd.get_ref().set_init(info)
    }
    pub fn set_rto(&self, info: RtoInfo) -> Result<()> {
        self.afd.get_ref().set_rto(info)
    }
    pub fn set_nodelay(&self, enable: bool) -> Result<()> {
        self.afd.get_ref().set_nodelay(enable)
    }
    /// See [`SctpSocket::set_primary_addr`].
    pub fn set_primary_addr(&self, addr: std::net::SocketAddr) -> Result<()> {
        self.afd.get_ref().set_primary_addr(addr)
    }
    pub fn primary_addr(&self) -> Result<std::net::SocketAddr> {
        self.afd.get_ref().primary_addr()
    }
    pub fn set_rcvbuf(&self, size: i32) -> Result<()> {
        self.afd.get_ref().set_rcvbuf(size)
    }
    pub fn set_sndbuf(&self, size: i32) -> Result<()> {
        self.afd.get_ref().set_sndbuf(size)
    }
    /// See [`SctpSocket::peer_addrs`].
    pub fn peer_addrs(&self) -> Result<Vec<std::net::SocketAddr>> {
        self.afd.get_ref().peer_addrs()
    }
    /// See [`SctpSocket::local_addrs`].
    pub fn local_addrs(&self) -> Result<Vec<std::net::SocketAddr>> {
        self.afd.get_ref().local_addrs()
    }
    /// See [`SctpSocket::status`].
    pub fn status(&self) -> Result<AssocStatus> {
        self.afd.get_ref().status()
    }
    /// See [`SctpSocket::set_path_params`].
    pub fn set_path_params(
        &self,
        addr: Option<std::net::SocketAddr>,
        params: PathParams,
    ) -> Result<()> {
        self.afd.get_ref().set_path_params(addr, params)
    }
    /// See [`SctpSocket::path_params`].
    pub fn path_params(&self, addr: Option<std::net::SocketAddr>) -> Result<PathConfig> {
        self.afd.get_ref().path_params(addr)
    }
    /// See [`SctpSocket::set_assoc_params`].
    pub fn set_assoc_params(&self, params: AssocParams) -> Result<()> {
        self.afd.get_ref().set_assoc_params(params)
    }
    /// See [`SctpSocket::assoc_params`].
    pub fn assoc_params(&self) -> Result<AssocConfig> {
        self.afd.get_ref().assoc_params()
    }
    /// See [`SctpSocket::set_reuse_addr`].
    pub fn set_reuse_addr(&self, enable: bool) -> Result<()> {
        self.afd.get_ref().set_reuse_addr(enable)
    }
    /// See [`SctpSocket::set_abort_on_close`]. There is no timed linger on this
    /// type: it would block the executor thread when the socket is dropped.
    pub fn set_abort_on_close(&self, enable: bool) -> Result<()> {
        self.afd.get_ref().set_abort_on_close(enable)
    }
    pub fn getsocketname(&self) -> Result<std::net::SocketAddr> {
        self.afd.get_ref().getsocketname()
    }
    pub fn getpeername(&self) -> Result<std::net::SocketAddr> {
        self.afd.get_ref().getpeername()
    }

    pub fn shutdown(&self, how: std::net::Shutdown) -> Result<()> {
        self.afd.get_ref().shutdown(how)
    }

    pub(crate) fn poll_read_priv(
        &self,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf,
    ) -> Poll<Result<()>> {
        loop {
            //let mut guard = ready!(self.afd.poll_read_ready(cx))?;
            let mut guard = match self.afd.poll_read_ready(cx) {
                core::task::Poll::Ready(t) => t,
                core::task::Poll::Pending => return core::task::Poll::Pending,
            }?;
            match guard.try_io(|inner| inner.get_ref().read(buf.initialize_unfilled())) {
                Ok(result) => {
                    buf.advance(result?);
                    return Poll::Ready(Ok(()));
                }
                Err(_would_block) => continue,
            }
        }
    }

    pub(crate) fn poll_write_priv(
        &self,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::prelude::v1::Result<usize, std::io::Error>> {
        loop {
            let mut guard = match self.afd.poll_write_ready(cx) {
                core::task::Poll::Ready(t) => t,
                core::task::Poll::Pending => return core::task::Poll::Pending,
            }?;

            match guard.try_io(|inner| inner.get_ref().write(buf)) {
                Ok(result) => return Poll::Ready(result),
                Err(_would_block) => continue,
            }
        }
    }
    /// Sets the PPID that `sendmsg_def` and `AsyncWrite` send, in host order.
    pub fn set_ppid(&mut self, ppid: u32) {
        self.afd.get_mut().set_ppid(ppid)
    }
}
