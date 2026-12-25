//! The HTTP accept loop.
//!
//! `axum::serve` sets no header read timeout, so a client that opens a TCP
//! connection and never finishes its request holds a socket and a task
//! forever, without counting against any connection limit (those apply only
//! once a WebSocket upgrade reaches the handler). This loop drives hyper
//! directly so the request head, and every idle keep-alive wait after it, has
//! a deadline. Only HTTP/1.1 is served: WebSocket upgrades and health checks
//! need nothing else, and reverse proxies speak HTTP/1.1 to their backends.

use axum::extract::ConnectInfo;
use axum::Router;
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::Request;
use hyper_util::rt::{TokioIo, TokioTimer};
use hyper_util::service::TowerToHyperService;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::sync::watch;
use tower::ServiceExt;

/// Serves `router` on `listener` until `shutdown` turns true, then stops
/// accepting and returns. Requests in flight are finished in the background;
/// WebSocket sessions watch `shutdown` themselves.
///
/// Each connection must deliver its request head within `header_timeout`.
/// Handlers see the TCP peer as `ConnectInfo<SocketAddr>`.
pub async fn serve(listener: TcpListener, router: Router, header_timeout: Duration, mut shutdown: watch::Receiver<bool>) {
    loop {
        let (tcp, addr) = tokio::select! {
            result = listener.accept() => match result {
                Ok(accepted) => accepted,
                Err(error) => {
                    // Out of file descriptors and the like: back off instead
                    // of spinning. A peer that reset before accept is routine.
                    if !matches!(error.kind(), std::io::ErrorKind::ConnectionAborted | std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::ConnectionRefused) {
                        log::warn!("accept failed: {error}");
                        tokio::time::sleep(Duration::from_secs(1)).await;
                    }
                    continue;
                }
            },
            () = stopped(&mut shutdown) => break,
        };
        // Nagle would delay small input and control frames behind video.
        let _ = tcp.set_nodelay(true);
        // Keep the kernel's unsent backlog small so queued frames wait in the
        // per-peer queue, where backpressure reaches the sending host.
        let _ = limit_unsent(&tcp);
        let service = TowerToHyperService::new(router.clone().map_request(move |mut request: Request<Incoming>| {
            request.extensions_mut().insert(ConnectInfo(addr));
            request
        }));
        let mut shutdown = shutdown.clone();
        tokio::spawn(async move {
            let mut builder = http1::Builder::new();
            builder.timer(TokioTimer::new()).header_read_timeout(header_timeout);
            let connection = builder.serve_connection(TokioIo::new(tcp), service).with_upgrades();
            tokio::pin!(connection);
            tokio::select! {
                _ = connection.as_mut() => return,
                () = stopped(&mut shutdown) => connection.as_mut().graceful_shutdown(),
            }
            let _ = connection.await;
        });
    }
}

/// Resolves once `shutdown` is true. A dropped sender means nobody can ask
/// for shutdown any more, so that waits forever rather than stopping.
pub(crate) async fn stopped(shutdown: &mut watch::Receiver<bool>) {
    if shutdown.wait_for(|stop| *stop).await.is_err() { std::future::pending::<()>().await; }
}

/// Unsent bytes the kernel may hold per socket (TCP_NOTSENT_LOWAT). Bytes in
/// flight on the wire are not limited, so throughput is unaffected.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) const NOTSENT_LOWAT: i32 = 32 * 1024;

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn limit_unsent(tcp: &tokio::net::TcpStream) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    #[cfg(target_os = "linux")]
    const TCP_NOTSENT_LOWAT: libc::c_int = libc::TCP_NOTSENT_LOWAT;
    // From <netinet/tcp.h>; libc does not export it for Apple targets.
    #[cfg(target_os = "macos")]
    const TCP_NOTSENT_LOWAT: libc::c_int = 0x201;
    let value: libc::c_int = NOTSENT_LOWAT;
    // SAFETY: a valid socket fd and a pointer to a c_int of the given size.
    let result = unsafe {
        libc::setsockopt(
            tcp.as_raw_fd(),
            libc::IPPROTO_TCP,
            TCP_NOTSENT_LOWAT,
            (&value as *const libc::c_int).cast(),
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        )
    };
    if result == 0 { Ok(()) } else { Err(std::io::Error::last_os_error()) }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub(crate) fn limit_unsent(_tcp: &tokio::net::TcpStream) -> std::io::Result<()> {
    Ok(())
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests {
    use std::os::fd::AsRawFd;

    #[tokio::test]
    async fn accepted_sockets_limit_unsent_bytes() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let tcp = tokio::net::TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
        super::limit_unsent(&tcp).unwrap();
        #[cfg(target_os = "linux")]
        let option = libc::TCP_NOTSENT_LOWAT;
        #[cfg(target_os = "macos")]
        let option = 0x201;
        let mut value: libc::c_int = 0;
        let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
        // SAFETY: a valid fd and an out pointer of the given size.
        let result = unsafe { libc::getsockopt(tcp.as_raw_fd(), libc::IPPROTO_TCP, option, (&mut value as *mut libc::c_int).cast(), &mut len) };
        assert_eq!(result, 0);
        assert_eq!(value, super::NOTSENT_LOWAT);
    }
}
