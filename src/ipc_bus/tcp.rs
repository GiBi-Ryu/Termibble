use std::io::{self, Write};
use std::net::{IpAddr, Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::core_state::NormalizedEvent;
use crate::ipc_bus::EventSink;
use crate::ipc_bus::protocol::{
    IpcError, MAX_WIRE_MESSAGE_BYTES, decode_event_line, read_bounded_line_until,
};

#[derive(Debug)]
struct Worker {
    handle: JoinHandle<()>,
    control_stream: Option<TcpStream>,
}

#[derive(Debug)]
pub struct TcpListenerHandle {
    addr: SocketAddr,
    shutdown: Arc<AtomicBool>,
    accept_thread: Option<JoinHandle<()>>,
    workers: Arc<Mutex<Vec<Worker>>>,
}

impl TcpListenerHandle {
    pub fn local_addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn shutdown(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        if let Some(handle) = self.accept_thread.take() {
            let _ = handle.join();
        }
        if let Ok(mut workers) = self.workers.lock() {
            for worker in workers.drain(..) {
                if let Some(stream) = worker.control_stream {
                    let _ = stream.shutdown(Shutdown::Both);
                }
                let _ = worker.handle.join();
            }
        }
    }
}

impl Drop for TcpListenerHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn spawn_tcp_listener(
    sink: EventSink,
    read_timeout: Duration,
    connection_deadline: Duration,
    max_concurrent: usize,
    poll_interval: Duration,
) -> Result<(SocketAddr, TcpListenerHandle), IpcError> {
    let bind_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0);
    let listener = TcpListener::bind(bind_addr)
        .map_err(|source| IpcError::io("binding loopback IPC TCP listener", source))?;
    listener
        .set_nonblocking(true)
        .map_err(|source| IpcError::io("configuring non-blocking IPC listener", source))?;
    let addr = listener
        .local_addr()
        .map_err(|source| IpcError::io("reading IPC listener address", source))?;

    let shutdown = Arc::new(AtomicBool::new(false));
    let workers: Arc<Mutex<Vec<Worker>>> = Arc::new(Mutex::new(Vec::new()));
    let active_workers = Arc::new(AtomicUsize::new(0));

    let thread_shutdown = Arc::clone(&shutdown);
    let thread_workers = Arc::clone(&workers);
    let thread_active = Arc::clone(&active_workers);
    let thread_poll = poll_interval.max(Duration::from_millis(1));
    let max_concurrent = max_concurrent.max(1);

    let accept_thread = thread::Builder::new()
        .name("termibble-ipc-tcp".to_owned())
        .spawn(move || {
            accept_loop(
                listener,
                sink,
                thread_shutdown,
                thread_workers,
                thread_active,
                read_timeout,
                connection_deadline,
                max_concurrent,
                thread_poll,
            );
        })
        .map_err(|source| IpcError::io("spawning IPC TCP listener thread", source))?;

    let handle = TcpListenerHandle {
        addr,
        shutdown,
        accept_thread: Some(accept_thread),
        workers,
    };
    Ok((addr, handle))
}

#[allow(clippy::too_many_arguments)]
fn accept_loop(
    listener: TcpListener,
    sink: EventSink,
    shutdown: Arc<AtomicBool>,
    workers: Arc<Mutex<Vec<Worker>>>,
    active_workers: Arc<AtomicUsize>,
    read_timeout: Duration,
    connection_deadline: Duration,
    max_concurrent: usize,
    poll_interval: Duration,
) {
    while !shutdown.load(Ordering::SeqCst) {
        match listener.accept() {
            Ok((stream, peer)) => {
                if !peer.ip().is_loopback() {
                    sink.reject();
                    continue;
                }
                if active_workers.load(Ordering::SeqCst) >= max_concurrent {
                    sink.reject();
                    let _ = stream.shutdown(Shutdown::Both);
                    continue;
                }
                let control_stream = stream.try_clone().ok();
                active_workers.fetch_add(1, Ordering::SeqCst);
                let worker_sink = sink.clone();
                let worker_active = Arc::clone(&active_workers);
                let spawned = thread::Builder::new()
                    .name("termibble-ipc-conn".to_owned())
                    .spawn(move || {
                        handle_connection(stream, &worker_sink, read_timeout, connection_deadline);
                        worker_active.fetch_sub(1, Ordering::SeqCst);
                    });
                match spawned {
                    Ok(handle) => {
                        if let Ok(mut guard) = workers.lock() {
                            guard.push(Worker {
                                handle,
                                control_stream,
                            });
                        }
                    }
                    Err(_) => {
                        active_workers.fetch_sub(1, Ordering::SeqCst);
                        sink.reject();
                    }
                }
                prune_finished(&workers);
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                if active_workers.load(Ordering::SeqCst) > 0 {
                    prune_finished(&workers);
                }
                thread::sleep(poll_interval);
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => {
                if active_workers.load(Ordering::SeqCst) > 0 {
                    prune_finished(&workers);
                }
                thread::sleep(poll_interval);
            }
        }
    }
    prune_finished(&workers);
}

fn prune_finished(workers: &Mutex<Vec<Worker>>) {
    if let Ok(mut guard) = workers.lock() {
        let mut kept = Vec::with_capacity(guard.len());
        for worker in guard.drain(..) {
            if worker.handle.is_finished() {
                let _ = worker.handle.join();
            } else {
                kept.push(worker);
            }
        }
        *guard = kept;
    }
}

fn handle_connection(
    mut stream: TcpStream,
    sink: &EventSink,
    read_timeout: Duration,
    connection_deadline: Duration,
) {
    let _ = stream.set_nodelay(true);
    if stream.set_read_timeout(Some(read_timeout)).is_err() {
        sink.reject();
        return;
    }
    let deadline = Instant::now().checked_add(connection_deadline);
    match read_bounded_line_until(&mut stream, MAX_WIRE_MESSAGE_BYTES, deadline) {
        Ok(Some(line)) => match decode_event_line(&line) {
            Ok(event) => sink.deliver(event),
            Err(_) => sink.reject(),
        },
        Ok(None) => {}
        Err(_) => sink.reject(),
    }
}

pub fn send_tcp_frame(addr: SocketAddr, line: &[u8], timeout: Duration) -> Result<(), IpcError> {
    if !addr.ip().is_loopback() || addr.port() == 0 {
        return Err(IpcError::InvalidEndpoint(format!(
            "{addr} is not a loopback endpoint"
        )));
    }
    if line.is_empty() {
        return Err(IpcError::EmptyMessage);
    }
    if line.last() != Some(&b'\n') {
        return Err(IpcError::invalid_field(
            "frame",
            "TCP frames must end with a newline",
        ));
    }
    let payload_len = line.len().saturating_sub(1);
    if payload_len > MAX_WIRE_MESSAGE_BYTES {
        return Err(IpcError::MessageTooLarge {
            len: payload_len,
            max: MAX_WIRE_MESSAGE_BYTES,
        });
    }

    let mut stream = match TcpStream::connect_timeout(&addr, timeout) {
        Ok(stream) => stream,
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
            ) =>
        {
            return Err(IpcError::Timeout("connecting to IPC TCP listener"));
        }
        Err(source) => {
            return Err(IpcError::io("connecting to IPC TCP listener", source));
        }
    };
    let _ = stream.set_nodelay(true);
    stream
        .set_write_timeout(Some(timeout))
        .map_err(|source| IpcError::io("configuring IPC TCP write timeout", source))?;
    stream.write_all(line).map_err(|error| {
        if matches!(
            error.kind(),
            io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
        ) {
            IpcError::Timeout("writing IPC TCP frame")
        } else {
            IpcError::io("writing IPC TCP frame", error)
        }
    })?;
    stream.flush().map_err(|error| {
        if matches!(
            error.kind(),
            io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
        ) {
            IpcError::Timeout("flushing IPC TCP frame")
        } else {
            IpcError::io("flushing IPC TCP frame", error)
        }
    })?;
    Ok(())
}

pub fn send_tcp_event(
    addr: SocketAddr,
    event: &NormalizedEvent,
    timeout: Duration,
) -> Result<(), IpcError> {
    let line = crate::ipc_bus::protocol::encode_event_line(event)?;
    send_tcp_frame(addr, &line, timeout)
}
