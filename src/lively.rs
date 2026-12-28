//! 连着的网线断没断，自己去探（TCP keepalive）：合上盖子、换了 Wi-Fi、开关代理以后，原来那条连接已经没了，可谁也不会来说一声，
//! 读回答的就一直等下去。ureq 自己的连接没有这个开关，这里替它连 TCP；代理、TLS 还是它的。
//! 闲着 30 秒开始问，10 秒一次，三次没回应系统就把它断掉，读的那边收到出错（brain.rs 接着做）

use std::io::{ErrorKind, Read, Write};
use std::net::TcpStream;
use std::time::Duration;

use ureq::unversioned::transport::{
    Buffers, ConnectProxyConnector, ConnectionDetails, Connector, Either, LazyBuffers, NextTimeout, RustlsConnector, Transport,
};
use ureq::{Error, Timeout};

const IDLE: i32 = 30;
const EVERY: i32 = 10;
const TIMES: i32 = 3;

thread_local! {
    /// 这个线程上最近一次去连，根本没连上
    static UNMET: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// 最近一次去连是不是根本没连上（问过就清掉）
pub fn unmet() -> bool {
    UNMET.take()
}

/// 同 ureq 自己的那一串，只换了连 TCP 的
pub fn connector() -> impl Connector {
    ().chain(ConnectProxyConnector::default()).chain(Tcp).chain(RustlsConnector::default())
}

#[derive(Debug)]
struct Tcp;

impl<In: Transport> Connector<In> for Tcp {
    type Out = Either<In, Line>;

    fn connect(&self, details: &ConnectionDetails, chained: Option<In>) -> Result<Option<Self::Out>, Error> {
        if let Some(chained) = chained {
            return Ok(Some(Either::A(chained)));
        }
        // 几个地址挨个试，时间先紧着前面的
        let mut left = details.timeout.not_zero().map(|left| *left);
        let mut last = Error::Io(ErrorKind::ConnectionRefused.into());
        for (at, address) in details.addrs.iter().enumerate() {
            let share = left.map(|left| if at + 1 < details.addrs.len() { left / 2 } else { left }.max(Duration::from_millis(10)));
            let begun = std::time::Instant::now();
            let tried = share.map_or_else(|| TcpStream::connect(address), |share| TcpStream::connect_timeout(address, share));
            left = left.map(|left| left.saturating_sub(begun.elapsed()));
            match tried {
                Ok(stream) => {
                    UNMET.set(false);
                    stream.set_nodelay(details.config.no_delay())?;
                    keep_alive(&stream);
                    let buffers = LazyBuffers::new(details.config.input_buffer_size(), details.config.output_buffer_size());
                    return Ok(Some(Either::B(Line { stream, buffers })));
                }
                Err(error) if error.kind() == ErrorKind::TimedOut => last = Error::Timeout(Timeout::Connect),
                Err(error) => last = Error::Io(error),
            }
        }
        UNMET.set(true);
        Err(last)
    }
}

#[derive(Debug)]
struct Line {
    stream: TcpStream,
    buffers: LazyBuffers,
}

/// 到时限了的（Unix 上是 WouldBlock）
fn said(error: std::io::Error, timeout: NextTimeout) -> Error {
    // 系统探出来断了的也叫 TimedOut，可它带着系统的编号
    let ours = error.kind() == ErrorKind::WouldBlock
        || error.kind() == ErrorKind::TimedOut && cfg!(windows) && error.raw_os_error() == Some(10060);
    if ours && timeout.not_zero().is_some() { Error::Timeout(timeout.reason) } else { Error::Io(error) }
}

impl Transport for Line {
    fn buffers(&mut self) -> &mut dyn Buffers {
        &mut self.buffers
    }

    fn transmit_output(&mut self, amount: usize, timeout: NextTimeout) -> Result<(), Error> {
        let timeout = timeout.for_write();
        self.stream.set_write_timeout(timeout.not_zero().map(|left| *left))?;
        self.stream.write_all(&self.buffers.output()[..amount]).map_err(|error| said(error, timeout))
    }

    fn await_input(&mut self, timeout: NextTimeout) -> Result<bool, Error> {
        let timeout = timeout.for_read();
        self.stream.set_read_timeout(timeout.not_zero().map(|left| *left))?;
        let amount = loop {
            match self.stream.read(self.buffers.input_append_buf()) {
                Err(error) if error.kind() == ErrorKind::Interrupted => {}
                read => break read.map_err(|error| said(error, timeout))?,
            }
        };
        self.buffers.input_appended(amount);
        Ok(amount > 0)
    }

    /// 留着的还能不能再用：没断、也没有多出来的
    fn is_open(&mut self) -> bool {
        let quiet = self.stream.set_nonblocking(true).is_ok()
            && matches!(self.stream.read(&mut [0]), Err(error) if error.kind() == ErrorKind::WouldBlock);
        quiet && self.stream.set_nonblocking(false).is_ok()
    }
}

/// 设不上的（少见的系统）照旧用
#[cfg(unix)]
fn keep_alive(stream: &TcpStream) {
    use std::os::fd::AsRawFd;
    #[cfg(target_vendor = "apple")]
    const FIRST: i32 = libc::TCP_KEEPALIVE;
    #[cfg(not(target_vendor = "apple"))]
    const FIRST: i32 = libc::TCP_KEEPIDLE;
    let tcp = libc::IPPROTO_TCP;
    let all =
        [(libc::SOL_SOCKET, libc::SO_KEEPALIVE, 1), (tcp, FIRST, IDLE), (tcp, libc::TCP_KEEPINTVL, EVERY), (tcp, libc::TCP_KEEPCNT, TIMES)];
    for (level, name, value) in all {
        unsafe { libc::setsockopt(stream.as_raw_fd(), level, name, (&raw const value).cast(), size_of::<i32>() as libc::socklen_t) };
    }
}

#[cfg(windows)]
fn keep_alive(stream: &TcpStream) {
    use std::os::windows::io::AsRawSocket;
    #[link(name = "ws2_32")]
    unsafe extern "system" {
        fn setsockopt(socket: usize, level: i32, name: i32, value: *const i32, size: i32) -> i32;
    }
    // SO_KEEPALIVE；TCP_KEEPIDLE、TCP_KEEPINTVL、TCP_KEEPCNT（Windows 10 1709 起）
    for (level, name, value) in [(0xffff, 8, 1), (6, 3, IDLE), (6, 17, EVERY), (6, 16, TIMES)] {
        unsafe { setsockopt(stream.as_raw_socket() as usize, level, name, &raw const value, 4) };
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::fd::AsRawFd;

    #[test]
    fn asks_whether_the_line_is_still_there() {
        let there = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let stream = TcpStream::connect(there.local_addr().unwrap()).unwrap();
        keep_alive(&stream);
        let read = |level, name| {
            let (mut value, mut size) = (0i32, size_of::<i32>() as libc::socklen_t);
            unsafe { libc::getsockopt(stream.as_raw_fd(), level, name, (&raw mut value).cast(), &mut size) };
            value
        };
        assert!(read(libc::SOL_SOCKET, libc::SO_KEEPALIVE) != 0);
        assert_eq!((read(libc::IPPROTO_TCP, libc::TCP_KEEPINTVL), read(libc::IPPROTO_TCP, libc::TCP_KEEPCNT)), (EVERY, TIMES));
    }
}
