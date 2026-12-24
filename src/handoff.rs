/// AI coded code for getting the connection from sni-router.
use std::ffi::CString;
use std::fs;
use std::io;
use std::io::Cursor;
use std::mem;
use std::net::TcpStream as StdTcpStream;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::FileTypeExt;
use std::os::unix::io::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixDatagram as StdUnixDatagram;
use std::path::Path;
use std::pin::Pin;
use std::ptr;
use std::task::{Context, Poll};

use futures_util::stream;
use log::warn;
use tokio::io::{AsyncRead, AsyncWrite, Interest, ReadBuf};
use tokio::net::{TcpStream, UnixDatagram};

const MAX_INITIAL_DATA: usize = 1024 * 1024;
const CMSG_SPACE_FD: usize =
    unsafe { libc::CMSG_SPACE(mem::size_of::<RawFd>() as libc::c_uint) as usize };

#[repr(C)]
union CmsgSpace {
    header: libc::cmsghdr,
    bytes: [u8; CMSG_SPACE_FD],
}

pub type PrefixedTcpStream = PrefixedIo<TcpStream>;

pub struct PrefixedIo<T> {
    prefix: Cursor<Vec<u8>>,
    inner: T,
}

impl<T> PrefixedIo<T> {
    pub fn new(inner: T, prefix: Vec<u8>) -> Self {
        Self {
            prefix: Cursor::new(prefix),
            inner,
        }
    }
}

impl PrefixedTcpStream {
    pub fn peer_addr(&self) -> io::Result<std::net::SocketAddr> {
        self.inner.peer_addr()
    }
}

impl<T: AsyncRead + Unpin> AsyncRead for PrefixedIo<T> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let pos = self.prefix.position() as usize;
        let prefix = self.prefix.get_ref();
        if pos < prefix.len() {
            let len = (prefix.len() - pos).min(buf.remaining());
            buf.put_slice(&prefix[pos..pos + len]);
            self.prefix.set_position((pos + len) as u64);
            return Poll::Ready(Ok(()));
        }

        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl<T: AsyncWrite + Unpin> AsyncWrite for PrefixedIo<T> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// Bind the handoff socket and apply the requested group and mode.
///
/// When a mode is requested, the socket file is created with no permissions
/// at all, and is only opened up to the final mode once the group has been
/// set. There is therefore no window where the socket is accessible to anyone
/// it shouldn't be. Without a mode, the socket gets the umask default, as
/// with any other bind.
///
/// Neither the group nor the mode change follows symlinks, so replacing the
/// socket path can't redirect them to another file.
pub fn bind(
    path: impl AsRef<Path>,
    group: Option<&str>,
    mode: Option<u32>,
) -> io::Result<UnixDatagram> {
    let path = path.as_ref();
    // Resolve the group before creating anything on disk.
    let gid = group.map(group_to_gid).transpose()?;
    let restrict = mode.is_some();

    let socket = match bind_new(path, restrict) {
        Ok(socket) => socket,
        Err(err) if err.kind() == io::ErrorKind::AddrInUse => {
            remove_stale_socket(path)?;
            bind_new(path, restrict)?
        }
        Err(err) => return Err(err),
    };

    if let Err(err) = configure_socket_path(path, gid, mode) {
        // Don't leave a half configured socket behind. With mode 000 it could
        // not even be probed for staleness on the next start.
        if let Err(rm_err) = fs::remove_file(path) {
            warn!(
                "failed to remove Unix socket {} after error: {rm_err}",
                path.display()
            );
        }
        return Err(err);
    }

    socket.set_nonblocking(true)?;
    UnixDatagram::from_std(socket)
}

/// Create a datagram socket and bind it to `path`.
///
/// If `restrict` is set, the socket file is created with mode 000.
fn bind_new(path: &Path, restrict: bool) -> io::Result<StdUnixDatagram> {
    let socket = StdUnixDatagram::unbound()?;
    if restrict {
        // On Linux the mode of the socket file created by bind() is the mode
        // of the socket inode, masked by umask. Clearing it before bind means
        // the file never exists with wider permissions.
        //
        // SAFETY: fchmod is called on a valid descriptor owned by `socket`.
        let ret = unsafe { libc::fchmod(socket.as_raw_fd(), 0) };
        if ret < 0 {
            return Err(io::Error::last_os_error());
        }
    }

    // SAFETY: sockaddr_un is plain data, for which all zeroes is valid.
    let mut addr: libc::sockaddr_un = unsafe { mem::zeroed() };
    addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
    let bytes = path.as_os_str().as_bytes();
    if bytes.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "path contains an interior NUL byte",
        ));
    }
    // Leave room for the terminating NUL.
    if bytes.len() >= addr.sun_path.len() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "path is too long for a Unix socket address",
        ));
    }
    for (dst, src) in addr.sun_path.iter_mut().zip(bytes) {
        *dst = *src as libc::c_char;
    }

    // SAFETY: addr is a fully initialized, NUL terminated sockaddr_un, and the
    // length passed is its size.
    let ret = unsafe {
        libc::bind(
            socket.as_raw_fd(),
            ptr::addr_of!(addr).cast(),
            mem::size_of::<libc::sockaddr_un>() as libc::socklen_t,
        )
    };
    if ret < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(socket)
}

fn configure_socket_path(
    path: &Path,
    gid: Option<libc::gid_t>,
    mode: Option<u32>,
) -> io::Result<()> {
    // Group first, so that the group bits of the mode never apply to the
    // wrong group.
    if let Some(gid) = gid {
        chgrp(path, gid)?;
    }
    if let Some(mode) = mode {
        chmod(path, mode)?;
    }
    Ok(())
}

pub fn incoming(
    socket: UnixDatagram,
) -> impl futures_util::Stream<Item = io::Result<PrefixedTcpStream>> + Send {
    stream::unfold(socket, |socket| async move {
        let item = next_handoff(&socket).await;
        Some((item, socket))
    })
}

async fn next_handoff(socket: &UnixDatagram) -> io::Result<PrefixedTcpStream> {
    loop {
        match receive_handoff(socket).await {
            Ok(stream) => return Ok(stream),
            Err(err) => warn!("failed to receive socket handoff: {err}"),
        }
    }
}

async fn receive_handoff(socket: &UnixDatagram) -> io::Result<PrefixedTcpStream> {
    let (initial_data, fd) = socket
        .async_io(Interest::READABLE, || recv_handoff(socket.as_raw_fd()))
        .await?;
    let stream = tcp_stream_from_fd(fd)?;
    Ok(PrefixedIo::new(stream, initial_data))
}

fn tcp_stream_from_fd(fd: OwnedFd) -> io::Result<TcpStream> {
    let std_stream = StdTcpStream::from(fd);
    std_stream.set_nonblocking(true)?;
    TcpStream::from_std(std_stream)
}

fn recv_handoff(control_fd: RawFd) -> io::Result<(Vec<u8>, OwnedFd)> {
    let mut initial_data = vec![0; MAX_INITIAL_DATA];
    let mut iov = libc::iovec {
        iov_base: initial_data.as_mut_ptr().cast(),
        iov_len: initial_data.len(),
    };
    let mut control = CmsgSpace {
        bytes: [0; CMSG_SPACE_FD],
    };

    // SAFETY: msghdr is fully initialized before it is passed to recvmsg.
    let mut msg: libc::msghdr = unsafe { mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = unsafe { control.bytes.as_mut_ptr().cast() };
    msg.msg_controllen = CMSG_SPACE_FD;

    // SAFETY: msg points to valid data/control buffers for recvmsg to fill.
    let nread = unsafe { libc::recvmsg(control_fd, &mut msg, 0) };
    if nread < 0 {
        return Err(io::Error::last_os_error());
    }

    let mut fds = extract_fds(&msg);
    if msg.msg_flags & libc::MSG_CTRUNC != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "handoff control message was truncated",
        ));
    }
    if msg.msg_flags & libc::MSG_TRUNC != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "handoff initial data was truncated",
        ));
    }

    initial_data.truncate(nread as usize);
    if fds.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "handoff did not include a file descriptor",
        ));
    }
    let fd = fds.remove(0);
    set_cloexec(fd.as_raw_fd())?;
    Ok((initial_data, fd))
}

fn set_cloexec(fd: RawFd) -> io::Result<()> {
    // SAFETY: fcntl is called with a valid descriptor received from the OS.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }

    // SAFETY: fcntl is called with a valid descriptor and descriptor flags.
    let ret = unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) };
    if ret < 0 {
        return Err(io::Error::last_os_error());
    }

    Ok(())
}

fn remove_stale_socket(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_socket() => {}
        Ok(_) => {
            return Err(io::Error::new(
                io::ErrorKind::AddrInUse,
                format!("{} exists and is not a Unix socket", path.display()),
            ));
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err),
    }

    match StdUnixDatagram::unbound()?.connect(path) {
        Ok(()) => Err(io::Error::new(
            io::ErrorKind::AddrInUse,
            format!("{} is already in use by another process", path.display()),
        )),
        Err(err) if err.kind() == io::ErrorKind::ConnectionRefused => {
            warn!("removing stale Unix socket {}", path.display());
            fs::remove_file(path)
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

fn chgrp(path: &Path, gid: libc::gid_t) -> io::Result<()> {
    let path = path_to_cstring(path)?;

    // SAFETY: path is a valid C string. uid -1 means leave owner unchanged.
    // lchown does not follow symlinks.
    let ret = unsafe { libc::lchown(path.as_ptr(), !0 as libc::uid_t, gid) };
    if ret < 0 {
        return Err(io::Error::last_os_error());
    }

    Ok(())
}

fn chmod(path: &Path, mode: u32) -> io::Result<()> {
    let path = path_to_cstring(path)?;

    // SAFETY: path is a valid C string and mode came from CLI parsing.
    // AT_SYMLINK_NOFOLLOW makes this fail, instead of changing the target, if
    // the path is a symlink.
    let ret = unsafe {
        libc::fchmodat(
            libc::AT_FDCWD,
            path.as_ptr(),
            mode as libc::mode_t,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if ret < 0 {
        return Err(io::Error::last_os_error());
    }

    Ok(())
}

fn path_to_cstring(path: &Path) -> io::Result<CString> {
    CString::new(path.as_os_str().as_bytes()).map_err(|err| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("path contains an interior NUL byte: {err}"),
        )
    })
}

fn group_to_gid(group: &str) -> io::Result<libc::gid_t> {
    if let Ok(gid) = group.parse::<libc::gid_t>() {
        return Ok(gid);
    }

    let group = CString::new(group).map_err(|err| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("group contains an interior NUL byte: {err}"),
        )
    })?;

    let mut buf_len = group_buffer_len();
    loop {
        let mut group_entry = mem::MaybeUninit::<libc::group>::uninit();
        let mut result = ptr::null_mut();
        let mut buf = vec![0; buf_len];

        // SAFETY: all pointers reference writable memory valid for this call.
        let ret = unsafe {
            libc::getgrnam_r(
                group.as_ptr(),
                group_entry.as_mut_ptr(),
                buf.as_mut_ptr(),
                buf.len(),
                &mut result,
            )
        };

        if ret == libc::ERANGE {
            buf_len *= 2;
            continue;
        }
        if ret != 0 {
            return Err(io::Error::from_raw_os_error(ret));
        }
        if result.is_null() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "group does not exist",
            ));
        }

        // SAFETY: getgrnam_r succeeded and initialized group_entry.
        return Ok(unsafe { group_entry.assume_init().gr_gid });
    }
}

fn group_buffer_len() -> usize {
    // SAFETY: sysconf has no memory safety requirements.
    let len = unsafe { libc::sysconf(libc::_SC_GETGR_R_SIZE_MAX) };
    if len > 0 {
        len as usize
    } else {
        16 * 1024
    }
}

fn extract_fds(msg: &libc::msghdr) -> Vec<OwnedFd> {
    let mut fds = Vec::new();

    // SAFETY: msg was filled by recvmsg, and libc CMSG helpers walk only the
    // control buffer described by msg.
    unsafe {
        let mut cmsg = libc::CMSG_FIRSTHDR(msg);
        while !cmsg.is_null() {
            let header = &*cmsg;
            if header.cmsg_level == libc::SOL_SOCKET && header.cmsg_type == libc::SCM_RIGHTS {
                let data_len = header.cmsg_len.saturating_sub(libc::CMSG_LEN(0) as usize);
                let fd_count = data_len / mem::size_of::<RawFd>();
                let data = libc::CMSG_DATA(cmsg).cast::<RawFd>();

                for i in 0..fd_count {
                    let fd = data.add(i).read_unaligned();
                    fds.push(OwnedFd::from_raw_fd(fd));
                }
            }
            cmsg = libc::CMSG_NXTHDR(msg, cmsg);
        }
    }

    fds
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io::Write;
    use std::net::{TcpListener, TcpStream as StdTcpStream};
    use std::os::unix::fs::{FileTypeExt, PermissionsExt};
    use std::os::unix::io::AsRawFd;
    use std::os::unix::net::UnixDatagram as StdUnixDatagram;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};

    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::{bind, bind_new, chmod, receive_handoff, CmsgSpace, PrefixedIo, CMSG_SPACE_FD};

    static NEXT_SOCKET: AtomicUsize = AtomicUsize::new(0);
    const CMSG_SPACE_THREE_FDS: usize = unsafe {
        libc::CMSG_SPACE((3 * std::mem::size_of::<libc::c_int>()) as libc::c_uint) as usize
    };

    #[repr(C)]
    union ThreeFdCmsgSpace {
        header: libc::cmsghdr,
        bytes: [u8; CMSG_SPACE_THREE_FDS],
    }

    #[tokio::test]
    async fn reads_prefix_before_inner_stream() {
        let (client, mut server) = tokio::io::duplex(64);
        let mut stream = PrefixedIo::new(client, b"hello ".to_vec());

        server.write_all(b"world").await.unwrap();
        drop(server);

        let mut out = String::new();
        stream.read_to_string(&mut out).await.unwrap();
        assert_eq!(out, "hello world");
    }

    #[tokio::test]
    async fn receives_fd_and_initial_data() {
        let (control_tx, control_rx) = StdUnixDatagram::pair().unwrap();
        control_rx.set_nonblocking(true).unwrap();
        let control_rx = tokio::net::UnixDatagram::from_std(control_rx).unwrap();

        let (mut client, server) = tcp_pair();
        send_fd_with_data(control_tx.as_raw_fd(), server.as_raw_fd(), b"hello ").unwrap();
        drop(server);

        client.write_all(b"world").unwrap();
        drop(client);

        let mut stream = receive_handoff(&control_rx).await.unwrap();
        let mut out = String::new();
        stream.read_to_string(&mut out).await.unwrap();
        assert_eq!(out, "hello world");
    }

    #[tokio::test]
    async fn serves_http_and_websocket_over_handoff() {
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::{client::IntoClientRequest, Message};

        let (control_tx, control_rx) = StdUnixDatagram::pair().unwrap();
        control_rx.set_nonblocking(true).unwrap();
        let control_rx = tokio::net::UnixDatagram::from_std(control_rx).unwrap();
        let routes =
            crate::filters::livecount(std::sync::Arc::new(crate::Registry::new(None, None)));
        let task = tokio::spawn(crate::server::run(routes, super::incoming(control_rx)));

        let result = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            let (client, server) = tcp_pair();
            client.set_nonblocking(true).unwrap();
            let mut client = tokio::net::TcpStream::from_std(client).unwrap();
            send_fd_with_data(
                control_tx.as_raw_fd(),
                server.as_raw_fd(),
                b"GET /livecount/",
            )
            .unwrap();
            drop(server);
            client
                .write_all(b"health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
                .await
                .unwrap();
            let mut response = String::new();
            client.read_to_string(&mut response).await.unwrap();
            assert!(response.starts_with("HTTP/1.1 200 OK\r\n"), "{response}");
            assert!(response.contains("Live counter:"));

            let (client, server) = tcp_pair();
            client.set_nonblocking(true).unwrap();
            server.set_nonblocking(true).unwrap();
            let client = tokio::net::TcpStream::from_std(client).unwrap();
            let mut server = tokio::net::TcpStream::from_std(server).unwrap();
            let mut request = "ws://localhost/livecount/ws?l=https%3A%2F%2Fexample.test%2Fpage"
                .into_client_request()
                .unwrap();
            request
                .headers_mut()
                .insert("origin", "https://example.test".parse().unwrap());
            let (handshake, ()) =
                tokio::join!(tokio_tungstenite::client_async(request, client), async {
                    // Mimic the router consuming a prefix of the upgrade request.
                    let mut prefix = [0; 4];
                    server.read_exact(&mut prefix).await.unwrap();
                    assert_eq!(&prefix, b"GET ");
                    let server = server.into_std().unwrap();
                    send_fd_with_data(control_tx.as_raw_fd(), server.as_raw_fd(), &prefix).unwrap();
                });
            let (mut websocket, response) = handshake.unwrap();
            assert_eq!(response.status(), 101);
            let count = websocket.next().await.unwrap().unwrap();
            assert_eq!(count.to_text().unwrap(), "1");
            websocket
                .send(Message::Ping(b"test".to_vec().into()))
                .await
                .unwrap();
            let pong = websocket.next().await.unwrap().unwrap();
            assert_eq!(pong, Message::Pong(b"test".to_vec().into()));
            websocket.close(None).await.unwrap();
        })
        .await;
        task.abort();
        result.expect("HTTP/WebSocket handoff timed out");
    }

    #[tokio::test]
    async fn closes_received_fds_when_control_message_is_truncated() {
        let (control_tx, control_rx) = StdUnixDatagram::pair().unwrap();
        control_rx.set_nonblocking(true).unwrap();
        let control_rx = tokio::net::UnixDatagram::from_std(control_rx).unwrap();

        let (_client, server) = tcp_pair();
        let Some(server_target) = fd_target(server.as_raw_fd()) else {
            return;
        };
        let Some(before) = count_fds_pointing_to(&server_target) else {
            return;
        };

        send_three_fds_with_data(control_tx.as_raw_fd(), server.as_raw_fd(), b"hello").unwrap();
        let err = match receive_handoff(&control_rx).await {
            Ok(_) => panic!("handoff unexpectedly accepted a truncated control message"),
            Err(err) => err,
        };

        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
        assert_eq!(count_fds_pointing_to(&server_target), Some(before));
    }

    #[tokio::test]
    async fn bind_removes_stale_socket_file() {
        let path = temp_socket_path("stale");
        cleanup_socket_path(&path);

        let stale = StdUnixDatagram::bind(&path).unwrap();
        drop(stale);

        let socket = bind(&path, None, None).unwrap();
        drop(socket);

        cleanup_socket_path(&path);
    }

    #[tokio::test]
    async fn bind_does_not_remove_active_socket_file() {
        let path = temp_socket_path("active");
        cleanup_socket_path(&path);

        let active = StdUnixDatagram::bind(&path).unwrap();
        let err = match bind(&path, None, None) {
            Ok(_) => panic!("bind unexpectedly replaced an active socket"),
            Err(err) => err,
        };

        assert_eq!(err.kind(), std::io::ErrorKind::AddrInUse);
        assert!(fs::symlink_metadata(&path).unwrap().file_type().is_socket());

        drop(active);
        cleanup_socket_path(&path);
    }

    #[tokio::test]
    async fn bind_applies_requested_mode() {
        let path = temp_socket_path("mode");
        cleanup_socket_path(&path);

        let socket = bind(&path, None, Some(0o620)).unwrap();
        assert_eq!(mode_of(&path), 0o620);
        drop(socket);

        cleanup_socket_path(&path);
    }

    #[test]
    fn restricted_socket_is_created_without_permissions() {
        let path = temp_socket_path("restricted");
        cleanup_socket_path(&path);

        let socket = bind_new(&path, true).unwrap();
        assert_eq!(mode_of(&path), 0);
        drop(socket);

        cleanup_socket_path(&path);
    }

    #[tokio::test]
    async fn bind_cleans_up_socket_when_group_change_fails() {
        // Only root may give a file away to an arbitrary group.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let path = temp_socket_path("badgroup");
        cleanup_socket_path(&path);

        // A numeric group that this process is almost certainly not in.
        assert!(bind(&path, Some("2147483000"), Some(0o660)).is_err());
        assert!(fs::symlink_metadata(&path).is_err());
    }

    #[test]
    fn chmod_does_not_follow_symlinks() {
        let target = temp_socket_path("chmod-target");
        let link = temp_socket_path("chmod-link");
        cleanup_socket_path(&target);
        cleanup_socket_path(&link);

        fs::write(&target, b"").unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o600)).unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();

        assert!(chmod(&link, 0o666).is_err());
        assert_eq!(mode_of(&target), 0o600);

        cleanup_socket_path(&link);
        cleanup_socket_path(&target);
    }

    fn mode_of(path: &Path) -> u32 {
        fs::symlink_metadata(path).unwrap().permissions().mode() & 0o7777
    }

    fn tcp_pair() -> (StdTcpStream, StdTcpStream) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let client = StdTcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (server, _addr) = listener.accept().unwrap();
        (client, server)
    }

    fn temp_socket_path(name: &str) -> PathBuf {
        let next = NEXT_SOCKET.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!(
            "livecount-{name}-{}-{next}.sock",
            std::process::id()
        ))
    }

    fn cleanup_socket_path(path: &PathBuf) {
        match fs::remove_file(path) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => panic!("failed to remove {}: {err}", path.display()),
        }
    }

    fn fd_target(fd: libc::c_int) -> Option<PathBuf> {
        fs::read_link(format!("/proc/self/fd/{fd}")).ok()
    }

    fn count_fds_pointing_to(target: &Path) -> Option<usize> {
        let entries = fs::read_dir("/proc/self/fd").ok()?;
        let count = entries
            .filter_map(|entry| entry.ok())
            .filter_map(|entry| fs::read_link(entry.path()).ok())
            .filter(|link| link == target)
            .count();
        Some(count)
    }

    fn send_fd_with_data(
        socket_fd: libc::c_int,
        fd_to_send: libc::c_int,
        data: &[u8],
    ) -> std::io::Result<usize> {
        let mut data = data.to_vec();
        let mut iov = libc::iovec {
            iov_base: data.as_mut_ptr().cast(),
            iov_len: data.len(),
        };
        let mut control = CmsgSpace {
            bytes: [0; CMSG_SPACE_FD],
        };

        // SAFETY: msghdr and cmsghdr are initialized below before sendmsg.
        let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = unsafe { control.bytes.as_mut_ptr().cast() };
        msg.msg_controllen = CMSG_SPACE_FD;

        // SAFETY: msg has a valid control buffer large enough for one fd.
        let written = unsafe {
            let cmsg = libc::CMSG_FIRSTHDR(&msg);
            (*cmsg).cmsg_level = libc::SOL_SOCKET;
            (*cmsg).cmsg_type = libc::SCM_RIGHTS;
            (*cmsg).cmsg_len =
                libc::CMSG_LEN(std::mem::size_of::<libc::c_int>() as libc::c_uint) as usize;
            libc::CMSG_DATA(cmsg)
                .cast::<libc::c_int>()
                .write(fd_to_send);
            libc::sendmsg(socket_fd, &msg, 0)
        };

        if written < 0 {
            Err(std::io::Error::last_os_error())
        } else {
            Ok(written as usize)
        }
    }

    fn send_three_fds_with_data(
        socket_fd: libc::c_int,
        fd_to_send: libc::c_int,
        data: &[u8],
    ) -> std::io::Result<usize> {
        let mut data = data.to_vec();
        let mut iov = libc::iovec {
            iov_base: data.as_mut_ptr().cast(),
            iov_len: data.len(),
        };
        let mut control = ThreeFdCmsgSpace {
            bytes: [0; CMSG_SPACE_THREE_FDS],
        };
        let fds = [fd_to_send; 3];

        // SAFETY: msghdr and cmsghdr are initialized below before sendmsg.
        let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = unsafe { control.bytes.as_mut_ptr().cast() };
        msg.msg_controllen = CMSG_SPACE_THREE_FDS;

        // SAFETY: msg has a valid control buffer large enough for three fds.
        let written = unsafe {
            let cmsg = libc::CMSG_FIRSTHDR(&msg);
            (*cmsg).cmsg_level = libc::SOL_SOCKET;
            (*cmsg).cmsg_type = libc::SCM_RIGHTS;
            (*cmsg).cmsg_len = libc::CMSG_LEN(std::mem::size_of_val(&fds) as libc::c_uint) as usize;
            libc::CMSG_DATA(cmsg)
                .cast::<libc::c_int>()
                .copy_from_nonoverlapping(fds.as_ptr(), fds.len());
            libc::sendmsg(socket_fd, &msg, 0)
        };

        if written < 0 {
            Err(std::io::Error::last_os_error())
        } else {
            Ok(written as usize)
        }
    }
}
