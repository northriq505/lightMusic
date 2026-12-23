//! Discord Rich Presence over the Discord desktop client's local
//! IPC named pipe (\\.\pipe\discord-ipc-0..9).
//!
//! One low-priority background thread owns the pipe. The UI only
//! posts snapshots (song + position + playing); this thread
//! connects/reconnects when Discord is running, throttles updates
//! through the pure Coalescer in crate::discord, and clears the
//! presence on stop/disable/quit. Every failure is silent apart
//! from a short startup.log line: no Discord, no presence, and
//! playback/UI never notice.

use crate::discord::{
    activity_json, encode_frame, handshake_payload, set_activity_payload, Coalescer,
    FrameDecoder, Presence, DISCORD_CLIENT_ID, OP_CLOSE, OP_FRAME, OP_HANDSHAKE, OP_PING,
    OP_PONG,
};
use super::log;
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::os::windows::io::AsRawHandle;
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

enum Msg {
    /// Latest desired presence; None clears it.
    Update(Option<Presence>),
    SetEnabled(bool),
    Shutdown,
}

pub struct DiscordRpc {
    tx: Sender<Msg>,
    join: Option<std::thread::JoinHandle<()>>,
}

impl DiscordRpc {
    pub fn new(enabled: bool) -> DiscordRpc {
        let (tx, rx) = mpsc::channel::<Msg>();
        let join = std::thread::spawn(move || Worker::new(enabled).run(rx));
        DiscordRpc {
            tx,
            join: Some(join),
        }
    }

    pub fn update(&self, presence: Option<Presence>) {
        let _ = self.tx.send(Msg::Update(presence));
    }

    pub fn set_enabled(&self, enabled: bool) {
        let _ = self.tx.send(Msg::SetEnabled(enabled));
    }

    /// Clear the presence and stop the thread (app closing).
    /// Bounded: the worker only ever does small pipe writes.
    pub fn shutdown(&mut self) {
        let _ = self.tx.send(Msg::Shutdown);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

fn lower_thread_priority() {
    use windows::Win32::System::Threading::{
        GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL,
    };
    unsafe {
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
    }
}

struct Worker {
    enabled: bool,
    current: Option<Presence>,
    pipe: Option<File>,
    decoder: FrameDecoder,
    coalescer: Coalescer,
    nonce: u64,
    started: Instant,
    next_connect: Instant,
    /// Log "not reachable" once per streak, not every retry.
    unreachable_logged: bool,
    id_warned: bool,
}

impl Worker {
    fn new(enabled: bool) -> Worker {
        Worker {
            enabled,
            current: None,
            pipe: None,
            decoder: FrameDecoder::default(),
            coalescer: Coalescer::new(),
            nonce: 0,
            started: Instant::now(),
            next_connect: Instant::now(),
            unreachable_logged: false,
            id_warned: false,
        }
    }

    fn now_ms(&self) -> u64 {
        self.started.elapsed().as_millis() as u64
    }

    fn run(&mut self, rx: mpsc::Receiver<Msg>) {
        lower_thread_priority();
        loop {
            match rx.recv_timeout(Duration::from_millis(200)) {
                Ok(msg) => {
                    if self.handle(msg) {
                        return;
                    }
                    while let Ok(msg) = rx.try_recv() {
                        if self.handle(msg) {
                            return;
                        }
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return,
            }
            self.tick();
        }
    }

    /// Returns true when the thread should exit.
    fn handle(&mut self, msg: Msg) -> bool {
        match msg {
            Msg::Update(presence) => {
                let clearing = presence.is_none();
                self.current = presence;
                if self.enabled && self.pipe.is_some() {
                    // Stop/queue-end clears at once; song changes
                    // go through the throttle/coalescer.
                    self.push_current(clearing);
                }
                false
            }
            Msg::SetEnabled(enabled) => {
                if enabled {
                    self.enabled = true;
                    self.next_connect = Instant::now();
                } else {
                    if self.pipe.is_some() {
                        self.push_clear();
                    }
                    self.pipe = None;
                    self.enabled = false;
                }
                false
            }
            Msg::Shutdown => {
                if self.pipe.is_some() {
                    self.push_clear();
                }
                self.pipe = None;
                true
            }
        }
    }

    fn tick(&mut self) {
        if !self.enabled || self.current.is_none() {
            return;
        }
        if self.pipe.is_none() {
            if Instant::now() >= self.next_connect {
                self.connect();
            }
            return;
        }
        self.drain_reads();
        if self.pipe.is_some() {
            if let Some(activity) = self.coalescer.poll(self.now_ms()) {
                self.write_activity(&activity);
            }
        }
    }

    /// Activity JSON string for the current snapshot ("null" =
    /// clear). The nonce is added at write time so the coalescer
    /// can dedupe identical activities.
    fn current_activity(&self) -> String {
        match &self.current {
            Some(p) => activity_json(p).to_string(),
            None => "null".to_string(),
        }
    }

    fn push_current(&mut self, priority: bool) {
        let activity = self.current_activity();
        let now = self.now_ms();
        let ready = if priority {
            self.coalescer.offer_priority(now, activity)
        } else {
            self.coalescer.offer(now, activity)
        };
        if let Some(activity) = ready {
            self.write_activity(&activity);
        }
    }

    fn push_clear(&mut self) {
        let now = self.now_ms();
        if let Some(activity) = self.coalescer.offer_priority(now, "null".to_string()) {
            self.write_activity(&activity);
        }
    }

    fn write_activity(&mut self, activity_json_str: &str) {
        self.nonce += 1;
        let activity: Option<serde_json::Value> = serde_json::from_str::<serde_json::Value>(
            activity_json_str,
        )
        .ok()
        .filter(|v| !v.is_null());
        let payload = set_activity_payload(
            std::process::id(),
            activity,
            &format!("lm{}", self.nonce),
        );
        self.write_frame(OP_FRAME, &payload);
    }

    fn write_frame(&mut self, opcode: u32, payload: &str) {
        let Some(pipe) = &mut self.pipe else { return };
        let frame = encode_frame(opcode, payload);
        if pipe.write_all(&frame).and_then(|_| pipe.flush()).is_err() {
            self.disconnect("write failed");
        }
    }

    fn disconnect(&mut self, why: &str) {
        if self.pipe.take().is_some() {
            log::log(&format!("discord rpc: disconnected ({why}), will retry"));
        }
        self.decoder = FrameDecoder::default();
        self.coalescer.reset();
        self.next_connect = Instant::now() + Duration::from_secs(5);
    }

    fn connect(&mut self) {
        if DISCORD_CLIENT_ID == "0" {
            if !self.id_warned {
                self.id_warned = true;
                log::log("discord rpc: application id not set yet, presence disabled");
            }
            // Nothing to retry until a rebuild fills the ID in.
            self.next_connect = Instant::now() + Duration::from_secs(3600);
            return;
        }
        for i in 0..10 {
            let path = format!(r"\\.\pipe\discord-ipc-{i}");
            let Ok(mut pipe) = OpenOptions::new().read(true).write(true).open(&path) else {
                continue;
            };
            let frame = encode_frame(OP_HANDSHAKE, &handshake_payload(DISCORD_CLIENT_ID));
            if pipe.write_all(&frame).and_then(|_| pipe.flush()).is_err() {
                continue;
            }
            if self.wait_ready(&mut pipe) {
                self.pipe = Some(pipe);
                self.decoder = FrameDecoder::default();
                self.coalescer.reset();
                self.unreachable_logged = false;
                log::log("discord rpc: connected");
                self.push_current(false);
                return;
            }
        }
        if !self.unreachable_logged {
            self.unreachable_logged = true;
            log::log("discord rpc: Discord not reachable, retrying in background");
        }
        self.next_connect = Instant::now() + Duration::from_secs(10);
    }

    /// After the handshake Discord sends a READY dispatch; a wrong
    /// application id gets the pipe closed instead.
    fn wait_ready(&mut self, pipe: &mut File) -> bool {
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut decoder = FrameDecoder::default();
        while Instant::now() < deadline {
            match read_available(pipe) {
                Ok(Some(bytes)) => {
                    decoder.push(&bytes);
                    while let Some((opcode, payload)) = decoder.next_frame() {
                        if opcode == OP_CLOSE {
                            return false;
                        }
                        if opcode == OP_FRAME && payload.contains("\"READY\"") {
                            return true;
                        }
                    }
                }
                Ok(None) => std::thread::sleep(Duration::from_millis(25)),
                Err(()) => return false,
            }
        }
        false
    }

    /// Read whatever Discord sent (PING, errors, close) without
    /// ever blocking the worker loop.
    fn drain_reads(&mut self) {
        let Some(pipe) = &mut self.pipe else { return };
        match read_available(pipe) {
            Ok(Some(bytes)) => {
                self.decoder.push(&bytes);
                while let Some((opcode, payload)) = self.decoder.next_frame() {
                    match opcode {
                        OP_PING => self.write_frame(OP_PONG, &payload),
                        OP_CLOSE => {
                            self.disconnect("closed by Discord");
                            return;
                        }
                        OP_FRAME if payload.contains("\"evt\":\"ERROR\"") => {
                            log::log("discord rpc: Discord reported an error");
                        }
                        _ => {}
                    }
                    if self.pipe.is_none() {
                        return;
                    }
                }
            }
            Ok(None) => {}
            Err(()) => self.disconnect("read failed"),
        }
    }
}

/// Non-blocking pipe read via PeekNamedPipe: Ok(Some) = bytes,
/// Ok(None) = nothing waiting, Err = pipe broken/closed.
fn read_available(pipe: &mut File) -> Result<Option<Vec<u8>>, ()> {
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::System::Pipes::PeekNamedPipe;
    let mut available: u32 = 0;
    let ok = unsafe {
        PeekNamedPipe(
            HANDLE(pipe.as_raw_handle()),
            None,
            0,
            None,
            Some(&mut available),
            None,
        )
    };
    if ok.is_err() {
        return Err(());
    }
    if available == 0 {
        return Ok(None);
    }
    let mut buf = vec![0u8; (available as usize).min(8192)];
    match pipe.read(&mut buf) {
        Ok(0) => Err(()),
        Ok(n) => {
            buf.truncate(n);
            Ok(Some(buf))
        }
        Err(_) => Err(()),
    }
}
