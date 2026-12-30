use super::*;
use std::io::{BufRead, BufReader};
use std::sync::atomic::AtomicBool;
use std::thread;
use std::time::Instant;

/// The host side of one claimed block, in Rust, for native tests.
struct HostConn {
    table: Arc<Table>,
    block: usize,
}

impl HostConn {
    fn claim(table: &Arc<Table>) -> Option<Self> {
        for block in 0..table.count {
            let state_word = table.state_word(block);
            if state_word
                .compare_exchange(
                    STATE_FREE,
                    STATE_CLAIMED,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                )
                .is_ok()
            {
                table.in_write(block).store(0, Ordering::Relaxed);
                table.in_read(block).store(0, Ordering::Relaxed);
                table.out_write(block).store(0, Ordering::Relaxed);
                table.out_read(block).store(0, Ordering::Relaxed);
                let generation = table.generation(block).load(Ordering::Relaxed);
                table
                    .generation(block)
                    .store(generation.wrapping_add(1), Ordering::Release);
                table.doorbell().fetch_add(1, Ordering::AcqRel);
                futex_notify(table.doorbell());
                return Some(Self {
                    table: Arc::clone(table),
                    block,
                });
            }
        }
        None
    }

    fn claim_wait(table: &Arc<Table>, timeout: Duration) -> Self {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(conn) = Self::claim(table) {
                return conn;
            }
            assert!(
                Instant::now() < deadline,
                "no free IPC block became available"
            );
            thread::sleep(Duration::from_millis(1));
        }
    }

    fn state(&self) -> u32 {
        self.table.state_word(self.block).load(Ordering::Acquire)
    }

    fn write(&self, bytes: &[u8]) {
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut written = 0;
        while written < bytes.len() {
            assert!(
                Instant::now() < deadline,
                "host write timed out on block {}",
                self.block
            );
            let write_word = self.table.in_write(self.block);
            let read_word = self.table.in_read(self.block);
            let write = write_word.load(Ordering::Acquire);
            let read = read_word.load(Ordering::Acquire);
            let cap = self.table.in_cap(self.block);
            let used = write.wrapping_sub(read);
            let free = cap.wrapping_sub(used);
            if free > 0 {
                let n = (bytes.len() - written).min(free as usize);
                let address = self.table.in_addr(self.block);
                let mask = cap as usize - 1;
                let start = (write as usize) & mask;
                let first = n.min(cap as usize - start);
                // SAFETY: ring memory in the table's leaked backing.
                unsafe {
                    let dst = self.table.resolve(address);
                    std::ptr::copy_nonoverlapping(bytes[written..].as_ptr(), dst.add(start), first);
                    if n > first {
                        std::ptr::copy_nonoverlapping(
                            bytes[written + first..].as_ptr(),
                            dst,
                            n - first,
                        );
                    }
                }
                write_word.store(write.wrapping_add(n as u32), Ordering::Release);
                futex_notify(write_word);
                written += n;
                continue;
            }
            futex_wait(read_word, read, Some(Duration::from_millis(20)));
        }
    }

    fn read(&self, buf: &mut [u8]) -> usize {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            assert!(
                Instant::now() < deadline,
                "host read timed out on block {} (state {})",
                self.block,
                self.state()
            );
            let write_word = self.table.out_write(self.block);
            let read_word = self.table.out_read(self.block);
            let write = write_word.load(Ordering::Acquire);
            let read = read_word.load(Ordering::Acquire);
            let available = write.wrapping_sub(read);
            if available > 0 {
                let n = (buf.len() as u32).min(available) as usize;
                let address = self.table.out_addr(self.block);
                let cap = self.table.out_cap(self.block);
                let mask = cap as usize - 1;
                let start = (read as usize) & mask;
                let first = n.min(cap as usize - start);
                // SAFETY: ring memory in the table's leaked backing.
                unsafe {
                    let src = self.table.resolve(address);
                    std::ptr::copy_nonoverlapping(src.add(start), buf.as_mut_ptr(), first);
                    if n > first {
                        std::ptr::copy_nonoverlapping(src, buf.as_mut_ptr().add(first), n - first);
                    }
                }
                read_word.store(read.wrapping_add(n as u32), Ordering::Release);
                futex_notify(read_word);
                return n;
            }
            let state = self.state();
            if state == STATE_ENGINE_CLOSED || state == STATE_FREE {
                return 0;
            }
            futex_wait(write_word, write, Some(Duration::from_millis(20)));
        }
    }

    fn read_line(&self) -> String {
        let mut out = Vec::new();
        let mut byte = [0u8; 1];
        loop {
            let n = self.read(&mut byte);
            assert!(n > 0, "connection closed before newline: {:?}", out);
            out.push(byte[0]);
            if byte[0] == b'\n' {
                return String::from_utf8(out).unwrap();
            }
        }
    }

    fn close(&self) {
        let state_word = self.table.state_word(self.block);
        loop {
            let state = state_word.load(Ordering::Acquire);
            match state {
                STATE_CLAIMED | STATE_ACCEPTED => {
                    if state_word
                        .compare_exchange(
                            state,
                            STATE_HOST_CLOSED,
                            Ordering::AcqRel,
                            Ordering::Acquire,
                        )
                        .is_ok()
                    {
                        self.table.doorbell().fetch_add(1, Ordering::AcqRel);
                        futex_notify(self.table.doorbell());
                        return;
                    }
                }
                _ => return,
            }
        }
    }

    /// Host side of the engine-closed handshake: once state 4 is
    /// observed, return the block to free and mark it closed.
    fn observe_closed_and_free(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let state_word = self.table.state_word(self.block);
        loop {
            if state_word
                .compare_exchange(
                    STATE_ENGINE_CLOSED,
                    STATE_FREE,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                )
                .is_ok()
            {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            thread::sleep(Duration::from_millis(1));
        }
    }
}

/// Echo server for a listener, stopping once `stop` is set. Handler
/// threads are joined before it returns so tests leave nothing behind.
fn spawn_echo(table: Arc<Table>, nonblocking: bool) -> (thread::JoinHandle<()>, Arc<AtomicBool>) {
    let listener = Listener::bind_table(table);
    listener.set_nonblocking(nonblocking).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_thread = Arc::clone(&stop);
    let handle = thread::spawn(move || {
        let mut workers = Vec::new();
        while !stop_thread.load(Ordering::Acquire) {
            match listener.accept() {
                Ok((stream, ())) => {
                    workers.push(thread::spawn(move || {
                        let mut reader = BufReader::new(stream.try_clone().unwrap());
                        let mut writer = stream;
                        let mut line = String::new();
                        loop {
                            match reader.read_line(&mut line) {
                                Ok(0) | Err(_) => break,
                                Ok(_) => {
                                    if writer.write_all(line.to_uppercase().as_bytes()).is_err() {
                                        break;
                                    }
                                    if writer.flush().is_err() {
                                        break;
                                    }
                                    line.clear();
                                }
                            }
                        }
                        let _ = writer.shutdown(Shutdown::Both);
                    }));
                }
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(1));
                }
                Err(_) => break,
            }
        }
        for worker in workers {
            let _ = worker.join();
        }
    });
    (handle, stop)
}

fn wait_state(table: &Table, block: usize, wanted: u32, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if table.state_word(block).load(Ordering::Acquire) == wanted {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn both_ends_exchange_lines_and_wrap_around_the_rings() {
    let table = Table::new(4, 64, false);
    let (server, stop) = spawn_echo(Arc::clone(&table), true);
    let host = HostConn::claim(&table).unwrap();
    host.write(b"status\n");
    assert_eq!(host.read_line(), "STATUS\n");
    // Longer than the 64-byte ring and wrapped: partial lines too.
    let long = "x".repeat(300) + "\n";
    host.write(b"par");
    thread::sleep(Duration::from_millis(5));
    host.write(&format!("tial {long}").into_bytes());
    assert_eq!(
        host.read_line(),
        format!("PARTIAL {}", "X".repeat(300) + "\n")
    );
    host.close();
    assert!(wait_state(
        &table,
        host.block,
        STATE_FREE,
        Duration::from_secs(2)
    ));
    stop.store(true, Ordering::Release);
    server.join().unwrap();
}

#[test]
fn blocking_accept_waits_for_a_host_claim() {
    let table = Table::new(2, 64, false);
    let listener = Listener::bind_table(Arc::clone(&table));
    let accept = thread::spawn(move || listener.accept().unwrap().0);
    thread::sleep(Duration::from_millis(30));
    let host = HostConn::claim(&table).unwrap();
    let mut engine = accept.join().unwrap();
    host.write(b"ping\n");
    let mut buf = [0u8; 5];
    let mut got = 0;
    while got < buf.len() {
        got += engine.read(&mut buf[got..]).unwrap();
    }
    assert_eq!(&buf, b"ping\n");
    engine.write_all(b"pong\n").unwrap();
    assert_eq!(host.read_line(), "pong\n");
    host.close();
    drop(engine);
    assert!(wait_state(
        &table,
        host.block,
        STATE_FREE,
        Duration::from_secs(2)
    ));
}

#[test]
fn host_close_wakes_a_blocked_engine_reader() {
    let table = Table::new(2, 64, false);
    let listener = Listener::bind_table(Arc::clone(&table));
    let host = HostConn::claim(&table).unwrap();
    let (engine, ()) = listener.accept().unwrap();
    let block = host.block;
    let reader = thread::spawn(move || {
        let mut stream = engine;
        let mut buf = [0u8; 16];
        let start = Instant::now();
        let n = stream.read(&mut buf).unwrap();
        (n, start.elapsed())
    });
    thread::sleep(Duration::from_millis(30));
    host.close();
    let (n, elapsed) = reader.join().unwrap();
    assert_eq!(n, 0);
    assert!(elapsed < Duration::from_secs(2), "close took {elapsed:?}");
    assert!(wait_state(
        &table,
        block,
        STATE_FREE,
        Duration::from_secs(2)
    ));
}

#[test]
fn shutdown_read_wakes_a_blocked_reader() {
    let table = Table::new(2, 64, false);
    let listener = Listener::bind_table(Arc::clone(&table));
    let host = HostConn::claim(&table).unwrap();
    let (engine, ()) = listener.accept().unwrap();
    let reader_side = engine.try_clone().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    thread::spawn(move || {
        let mut buf = [0u8; 8];
        let r = (&reader_side).read(&mut buf).map_err(|e| e.kind());
        let _ = tx.send(r);
    });
    thread::sleep(Duration::from_millis(30));
    engine.shutdown(Shutdown::Read).unwrap();
    let woke = rx.recv_timeout(Duration::from_secs(2));
    assert!(
        woke.is_ok(),
        "the reader stayed blocked after shutdown(Read)"
    );
    host.close();
    drop(engine);
    assert!(wait_state(
        &table,
        host.block,
        STATE_FREE,
        Duration::from_secs(2)
    ));
}

#[test]
fn engine_close_is_observed_and_the_block_is_reclaimed() {
    let table = Table::new(2, 64, false);
    let listener = Listener::bind_table(Arc::clone(&table));
    let host = HostConn::claim(&table).unwrap();
    let (engine, ()) = listener.accept().unwrap();
    engine.shutdown(Shutdown::Both).unwrap();
    assert!(host.observe_closed_and_free(Duration::from_secs(2)));
    assert!(wait_state(
        &table,
        host.block,
        STATE_FREE,
        Duration::from_secs(1)
    ));
    // The block is reusable with a new generation.
    let host2 = HostConn::claim(&table).unwrap();
    assert_eq!(host2.block, host.block);
    let (engine2, ()) = listener.accept().unwrap();
    host2.write(b"again\n");
    let mut buf = [0u8; 6];
    let mut engine2 = engine2;
    let mut got = 0;
    while got < buf.len() {
        got += engine2.read(&mut buf[got..]).unwrap();
    }
    assert_eq!(&buf, b"again\n");
    host2.close();
    drop(engine2);
    assert!(wait_state(
        &table,
        host2.block,
        STATE_FREE,
        Duration::from_secs(2)
    ));
}

#[test]
fn engine_drop_closes_the_connection() {
    let table = Table::new(2, 64, false);
    let listener = Listener::bind_table(Arc::clone(&table));
    let host = HostConn::claim(&table).unwrap();
    let (engine, ()) = listener.accept().unwrap();
    drop(engine);
    assert!(host.observe_closed_and_free(Duration::from_secs(2)));
}

#[test]
fn many_connections_reuse_all_blocks() {
    let table = Table::new(4, 64, false);
    let (server, stop) = spawn_echo(Arc::clone(&table), true);
    let mut threads = Vec::new();
    for id in 0..16 {
        let table = Arc::clone(&table);
        threads.push(thread::spawn(move || {
            let host = HostConn::claim_wait(&table, Duration::from_secs(5));
            let payload = format!("conn-{id}-{}\n", "z".repeat(100));
            host.write(payload.as_bytes());
            let reply = host.read_line();
            assert_eq!(reply, payload.to_uppercase());
            host.close();
            assert!(wait_state(
                &table,
                host.block,
                STATE_FREE,
                Duration::from_secs(5)
            ));
        }));
    }
    for thread in threads {
        thread.join().unwrap();
    }
    stop.store(true, Ordering::Release);
    server.join().unwrap();
}

#[test]
fn aborted_claim_returns_to_free() {
    let table = Table::new(1, 64, false);
    let listener = Listener::bind_table(Arc::clone(&table));
    let host = HostConn::claim(&table).unwrap();
    host.close();
    listener.set_nonblocking(true).unwrap();
    let err = listener.accept().unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::WouldBlock);
    assert!(wait_state(
        &table,
        host.block,
        STATE_FREE,
        Duration::from_secs(2)
    ));
    let host2 = HostConn::claim(&table).unwrap();
    assert_eq!(host2.block, 0);
    let (engine, ()) = listener.accept().unwrap();
    host2.write(b"ok\n");
    let mut engine = engine;
    let mut buf = [0u8; 3];
    let mut got = 0;
    while got < buf.len() {
        got += engine.read(&mut buf[got..]).unwrap();
    }
    assert_eq!(&buf, b"ok\n");
    host2.close();
    drop(engine);
    assert!(wait_state(&table, 0, STATE_FREE, Duration::from_secs(2)));
}
