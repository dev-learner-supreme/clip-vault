use std::cell::RefCell;
use std::io::{PipeReader, PipeWriter, Read, Write};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use calloop::channel::{Channel, Event as ChannelEvent};
use calloop::generic::Generic;
use calloop::timer::{TimeoutAction, Timer};
use calloop::{EventLoop, Interest, LoopHandle, LoopSignal, Mode, PostAction, RegistrationToken};
use calloop_wayland_source::WaylandSource;
use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};
use tokio::sync::watch;
use wayland_client::backend::ObjectId;
use wayland_client::globals::{GlobalList, GlobalListContents, registry_queue_init};
use wayland_client::protocol::{wl_registry, wl_seat};
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle, event_created_child};
use wayland_protocols::ext::data_control::v1::client::{
    ext_data_control_device_v1::{self, ExtDataControlDeviceV1},
    ext_data_control_manager_v1::ExtDataControlManagerV1,
    ext_data_control_offer_v1::{self, ExtDataControlOfferV1},
    ext_data_control_source_v1::{self, ExtDataControlSourceV1},
};
use wayland_protocols_wlr::data_control::v1::client::{
    zwlr_data_control_device_v1::{self, ZwlrDataControlDeviceV1},
    zwlr_data_control_manager_v1::ZwlrDataControlManagerV1,
    zwlr_data_control_offer_v1::{self, ZwlrDataControlOfferV1},
    zwlr_data_control_source_v1::{self, ZwlrDataControlSourceV1},
};

use crate::history::{
    CaptureState, EntryData, EntryKind, History, MAX_IMAGE_BYTES, MAX_TEXT_BYTES, Snapshot,
};
use crate::thumbnail;

const TEXT_MIMES: [&str; 6] = [
    "text/plain;charset=utf-8",
    "text/plain;charset=UTF-8",
    "UTF8_STRING",
    "text/plain",
    "STRING",
    "TEXT",
];

const IMAGE_MIMES: [&str; 4] = ["image/png", "image/jpeg", "image/bmp", "image/gif"];

const SERVED_TEXT_MIMES: [&str; 5] = [
    "text/plain;charset=utf-8",
    "UTF8_STRING",
    "text/plain",
    "STRING",
    "TEXT",
];

const PASSWORD_HINT_MIME: &str = "x-kde-passwordManagerHint";
const TRANSFER_TIMEOUT: Duration = Duration::from_secs(2);
const TRANSFER_CHUNK: usize = 64 * 1024;
const TRANSFER_BURST: usize = 4 * 1024 * 1024;
const WRITE_BURST: usize = 4 * 1024 * 1024;
const MAX_OUTGOING_TRANSFERS: usize = 8;

#[derive(Clone)]
pub struct ClipHandle {
    snapshots: watch::Receiver<Arc<Snapshot>>,
    commands: calloop::channel::Sender<ClipCommand>,
}

impl ClipHandle {
    pub fn snapshot(&self) -> Arc<Snapshot> {
        Arc::clone(&self.snapshots.borrow())
    }

    pub fn subscribe(&self) -> watch::Receiver<Arc<Snapshot>> {
        self.snapshots.clone()
    }

    pub fn send(&self, command: ClipCommand) {
        if self.commands.send(command).is_err() {
            eprintln!("clip-vault: the capture thread is gone");
        }
    }
}

#[derive(Debug)]
pub enum ClipCommand {
    Use(u64),
    Delete(u64),
    Clear,
    SetPrivate(bool),
}

pub fn spawn() -> (ClipHandle, JoinHandle<()>) {
    let (snapshot_tx, snapshot_rx) = watch::channel(Arc::new(Snapshot::default()));
    let (command_tx, command_rx) = calloop::channel::channel();

    let join = std::thread::Builder::new()
        .name("clip-vault-capture".into())
        .spawn(move || run(snapshot_tx, command_rx))
        .expect("the capture thread must start");

    (
        ClipHandle {
            snapshots: snapshot_rx,
            commands: command_tx,
        },
        join,
    )
}

fn unavailable(tx: &watch::Sender<Arc<Snapshot>>, reason: impl Into<String>) {
    let _ = tx.send(Arc::new(Snapshot {
        capture: CaptureState::Unavailable(reason.into()),
        ..Snapshot::default()
    }));
}

fn connect() -> Result<Connection, String> {
    let Some(runtime) = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from) else {
        return Err("XDG_RUNTIME_DIR is not set".into());
    };

    let mut candidates = Vec::new();
    if let Some(display) = std::env::var_os("WAYLAND_DISPLAY").map(PathBuf::from) {
        candidates.push(if display.is_absolute() {
            display
        } else {
            runtime.join(display)
        });
    }
    for index in 0..=8 {
        let path = runtime.join(format!("wayland-{index}"));
        if !candidates.contains(&path) {
            candidates.push(path);
        }
    }

    let mut failures = Vec::new();
    for path in candidates {
        if !path.exists() {
            continue;
        }
        match UnixStream::connect(&path) {
            Ok(socket) => match Connection::from_socket(socket) {
                Ok(connection) => return Ok(connection),
                Err(error) => failures.push(format!("{}: {error}", path.display())),
            },
            Err(error) => failures.push(format!("{}: {error}", path.display())),
        }
    }

    Err(if failures.is_empty() {
        "no Wayland compositor socket found".into()
    } else {
        failures.join("; ")
    })
}

#[derive(Debug, Default)]
struct OfferData {
    mimes: Mutex<Vec<String>>,
}

#[derive(Debug, Default)]
struct SourceData {
    flavors: Mutex<Vec<(String, Arc<[u8]>)>>,
}

#[derive(Clone, Debug)]
enum Manager {
    Ext(ExtDataControlManagerV1),
    Wlr(ZwlrDataControlManagerV1),
}

impl Manager {
    fn bind(globals: &GlobalList, qh: &QueueHandle<Runtime>) -> Result<Self, String> {
        if let Ok(manager) = globals.bind::<ExtDataControlManagerV1, _, _>(qh, 1..=1, ()) {
            return Ok(Self::Ext(manager));
        }
        if let Ok(manager) = globals.bind::<ZwlrDataControlManagerV1, _, _>(qh, 1..=2, ()) {
            return Ok(Self::Wlr(manager));
        }
        Err("the compositor offered no clipboard data-control protocol".into())
    }

    fn get_data_device(&self, seat: &wl_seat::WlSeat, qh: &QueueHandle<Runtime>) -> Device {
        match self {
            Self::Ext(manager) => Device::Ext(manager.get_data_device(seat, qh, ())),
            Self::Wlr(manager) => Device::Wlr(manager.get_data_device(seat, qh, ())),
        }
    }

    fn create_data_source(&self, qh: &QueueHandle<Runtime>) -> Source {
        match self {
            Self::Ext(manager) => {
                Source::Ext(manager.create_data_source(qh, SourceData::default()))
            }
            Self::Wlr(manager) => {
                Source::Wlr(manager.create_data_source(qh, SourceData::default()))
            }
        }
    }
}

#[derive(Clone, Debug)]
enum Device {
    Ext(ExtDataControlDeviceV1),
    Wlr(ZwlrDataControlDeviceV1),
}

impl Device {
    fn set_selection(&self, source: Option<&Source>) {
        match (self, source) {
            (Self::Ext(device), Some(Source::Ext(source))) => {
                device.set_selection(Some(source));
            }
            (Self::Wlr(device), Some(Source::Wlr(source))) => {
                device.set_selection(Some(source));
            }
            (Self::Ext(device), None) => device.set_selection(None),
            (Self::Wlr(device), None) => device.set_selection(None),
            _ => eprintln!("clip-vault: refusing to mix data-control protocols"),
        }
    }
}

#[derive(Clone, Debug)]
enum Offer {
    Ext(ExtDataControlOfferV1),
    Wlr(ZwlrDataControlOfferV1),
}

impl Offer {
    fn mimes(&self) -> Vec<String> {
        let data = match self {
            Self::Ext(offer) => offer.data::<OfferData>(),
            Self::Wlr(offer) => offer.data::<OfferData>(),
        };
        data.and_then(|data| data.mimes.lock().ok().map(|mimes| mimes.clone()))
            .unwrap_or_default()
    }

    fn receive(&self, mime: &str, fd: BorrowedFd<'_>) {
        match self {
            Self::Ext(offer) => offer.receive(mime.to_owned(), fd),
            Self::Wlr(offer) => offer.receive(mime.to_owned(), fd),
        }
    }

    fn destroy(&self) {
        match self {
            Self::Ext(offer) => offer.destroy(),
            Self::Wlr(offer) => offer.destroy(),
        }
    }
}

#[derive(Clone, Debug)]
enum Source {
    Ext(ExtDataControlSourceV1),
    Wlr(ZwlrDataControlSourceV1),
}

impl Source {
    fn offer(&self, mime: &str) {
        match self {
            Self::Ext(source) => source.offer(mime.to_owned()),
            Self::Wlr(source) => source.offer(mime.to_owned()),
        }
    }

    fn destroy(&self) {
        match self {
            Self::Ext(source) => source.destroy(),
            Self::Wlr(source) => source.destroy(),
        }
    }

    fn is(&self, id: &ObjectId) -> bool {
        match self {
            Self::Ext(source) => &source.id() == id,
            Self::Wlr(source) => &source.id() == id,
        }
    }

    fn data(&self) -> Option<&SourceData> {
        match self {
            Self::Ext(source) => source.data::<SourceData>(),
            Self::Wlr(source) => source.data::<SourceData>(),
        }
    }
}

struct Transfer {
    offer: Offer,
    kind: EntryKind,
    mime: String,
    reader_token: Option<RegistrationToken>,
    timer_token: Option<RegistrationToken>,
}

struct Owned {
    id: u64,
    kind: EntryKind,
    body: Arc<[u8]>,
}

struct OutgoingTransfer {
    id: u64,
    writer_token: Option<RegistrationToken>,
    timer_token: Option<RegistrationToken>,
}

struct Runtime {
    history: History,
    snapshot_tx: watch::Sender<Arc<Snapshot>>,
    revision: u64,
    toggle_count: u64,
    error: Option<String>,
    loop_handle: LoopHandle<'static, Runtime>,
    signal: LoopSignal,
    connection: Connection,
    qh: QueueHandle<Runtime>,
    manager: Manager,
    device: Device,
    source: Option<Source>,
    owned: Option<Owned>,
    transfer: Option<Transfer>,
    next_outgoing_id: u64,
    outgoing: Vec<OutgoingTransfer>,
}

impl Runtime {
    fn publish(&mut self) {
        self.revision = self.revision.wrapping_add(1);
        let capture = if let Some(reason) = self.error.clone() {
            CaptureState::Unavailable(reason)
        } else if self.history.private() {
            CaptureState::Paused
        } else {
            CaptureState::Active
        };
        let snapshot = Snapshot {
            capture,
            entries: self.history.snapshot(),
            revision: self.revision,
            toggle: self.toggle_count,
        };
        let _ = self.snapshot_tx.send(Arc::new(snapshot));
    }

    fn on_toggle(&mut self) {
        self.toggle_count = self.toggle_count.wrapping_add(1);
        self.publish();
    }

    fn on_command(&mut self, command: ClipCommand) {
        match command {
            ClipCommand::Use(id) => {
                if let Some(entry) = self.history.use_entry(id) {
                    self.serve_entry(id, entry);
                    self.publish();
                }
            }
            ClipCommand::Delete(id) => {
                if self.history.delete(id) {
                    if self.owned.as_ref().is_some_and(|owned| owned.id == id) {
                        self.clear_owned_selection();
                    }
                    self.publish();
                }
            }
            ClipCommand::Clear => {
                self.history.clear();
                self.clear_owned_selection();
                self.cancel_all_outgoing();
                self.publish();
            }
            ClipCommand::SetPrivate(private) => {
                if self.history.private() == private {
                    return;
                }
                self.history.set_private(private);
                if private {
                    self.cancel_transfer();
                    self.cancel_all_outgoing();
                }
                self.publish();
            }
        }
    }

    fn clear_owned_selection(&mut self) {
        self.owned = None;
        if let Some(previous) = self.source.take() {
            self.device.set_selection(None);
            previous.destroy();
            let _ = self.connection.flush();
        }
    }

    fn finish_outgoing(&mut self, id: u64) {
        if let Some(pos) = self.outgoing.iter().position(|entry| entry.id == id) {
            let entry = self.outgoing.remove(pos);
            if let Some(token) = entry.writer_token {
                self.loop_handle.remove(token);
            }
            if let Some(token) = entry.timer_token {
                self.loop_handle.remove(token);
            }
        }
    }

    fn cancel_all_outgoing(&mut self) {
        let pending = std::mem::take(&mut self.outgoing);
        for entry in pending {
            if let Some(token) = entry.writer_token {
                self.loop_handle.remove(token);
            }
            if let Some(token) = entry.timer_token {
                self.loop_handle.remove(token);
            }
        }
    }

    fn serve_entry(&mut self, id: u64, data: EntryData) {
        let source = self.manager.create_data_source(&self.qh);
        let mut flavors: Vec<(String, Arc<[u8]>)> = Vec::new();
        match data.kind {
            EntryKind::Text => {
                for mime in SERVED_TEXT_MIMES {
                    flavors.push((mime.to_owned(), Arc::clone(&data.body)));
                }
            }
            EntryKind::Image => {
                flavors.push((data.mime.clone(), Arc::clone(&data.body)));
            }
        }
        for (mime, _) in &flavors {
            source.offer(mime);
        }
        if let Some(source_data) = source.data()
            && let Ok(mut stored) = source_data.flavors.lock()
        {
            *stored = flavors;
        }

        self.owned = Some(Owned {
            id,
            kind: data.kind,
            body: data.body,
        });
        let previous = self.source.replace(source.clone());
        self.device.set_selection(Some(&source));
        if let Some(previous) = previous {
            previous.destroy();
        }
        if let Err(error) = self.connection.flush() {
            eprintln!("clip-vault: could not publish clipboard selection: {error}");
        }
    }

    fn on_selection(&mut self, offer: Option<Offer>) {
        self.cancel_transfer();

        let Some(offer) = offer else {
            return;
        };
        if self.history.private() {
            offer.destroy();
            return;
        }

        let offered = offer.mimes();
        if offered
            .iter()
            .any(|mime| mime.eq_ignore_ascii_case(PASSWORD_HINT_MIME))
        {
            offer.destroy();
            return;
        }

        let (kind, mime, limit) = if let Some(mime) = IMAGE_MIMES.iter().find_map(|candidate| {
            offered
                .iter()
                .find(|mime| mime.eq_ignore_ascii_case(candidate))
                .cloned()
        }) {
            (EntryKind::Image, mime, MAX_IMAGE_BYTES)
        } else if let Some(mime) = TEXT_MIMES.iter().find_map(|candidate| {
            offered
                .iter()
                .find(|mime| mime.eq_ignore_ascii_case(candidate))
                .cloned()
        }) {
            (EntryKind::Text, mime, MAX_TEXT_BYTES)
        } else {
            offer.destroy();
            return;
        };

        let (reader, writer) = match std::io::pipe() {
            Ok(pipe) => pipe,
            Err(error) => {
                eprintln!("clip-vault: could not create pipe: {error}");
                offer.destroy();
                return;
            }
        };
        if let Err(error) = set_nonblocking(reader.as_fd()) {
            eprintln!("clip-vault: could not make read pipe non-blocking: {error}");
            offer.destroy();
            return;
        }

        offer.receive(&mime, writer.as_fd());
        drop(writer);

        let incoming = Incoming {
            reader,
            buffer: RefCell::new(Vec::new()),
        };
        let reader_token = self
            .loop_handle
            .insert_source(
                Generic::new(incoming, Interest::READ, Mode::Level),
                move |_, incoming, runtime: &mut Runtime| {
                    let step = {
                        let mut buffer = incoming.buffer.borrow_mut();
                        pump_reader(&incoming.reader, &mut buffer, limit)
                    };

                    match step {
                        ReadStep::Reading => Ok(PostAction::Continue),
                        ReadStep::Finished => {
                            let body = std::mem::take(&mut *incoming.buffer.borrow_mut());
                            runtime.finish_from_reader(body);
                            Ok(PostAction::Remove)
                        }
                        ReadStep::TooLarge => {
                            runtime.fail_from_reader();
                            Ok(PostAction::Remove)
                        }
                        ReadStep::Failed(error) => {
                            eprintln!("clip-vault: clipboard read failed: {error}");
                            runtime.fail_from_reader();
                            Ok(PostAction::Remove)
                        }
                    }
                },
            )
            .ok();

        let Some(reader_token) = reader_token else {
            eprintln!("clip-vault: could not watch clipboard pipe");
            offer.destroy();
            return;
        };

        let timer_token = self
            .loop_handle
            .insert_source(
                Timer::from_duration(TRANSFER_TIMEOUT),
                |_, (), runtime: &mut Runtime| {
                    runtime.transfer_timed_out();
                    TimeoutAction::Drop
                },
            )
            .ok();

        self.transfer = Some(Transfer {
            offer,
            kind,
            mime,
            reader_token: Some(reader_token),
            timer_token,
        });
    }

    fn on_device_finished(&mut self) {
        self.cancel_transfer();
        self.error = Some("the compositor withdrew clipboard access".into());
        self.publish();
    }

    fn finish_from_reader(&mut self, body: Vec<u8>) {
        let Some(transfer) = self.transfer.take() else {
            return;
        };
        if let Some(token) = transfer.timer_token {
            self.loop_handle.remove(token);
        }
        transfer.offer.destroy();

        if self.history.private() {
            return;
        }

        match transfer.kind {
            EntryKind::Text => {
                let Ok(text) = String::from_utf8(body) else {
                    return;
                };
                if text.len() > MAX_TEXT_BYTES {
                    return;
                }
                let trimmed = text.trim();
                if trimmed.is_empty() {
                    return;
                }
                if let Some(owned) = &self.owned
                    && owned.kind == EntryKind::Text
                    && std::str::from_utf8(&owned.body).ok().map(str::trim) == Some(trimmed)
                {
                    return;
                }
                if self.history.add_text(text).is_some() {
                    self.publish();
                }
            }
            EntryKind::Image => {
                if body.len() > MAX_IMAGE_BYTES {
                    return;
                }
                if let Some(owned) = &self.owned
                    && owned.kind == EntryKind::Image
                    && owned.body.as_ref() == body.as_slice()
                {
                    return;
                }
                let Some(generated) = thumbnail::generate(&body) else {
                    return;
                };
                if self
                    .history
                    .add_image(
                        transfer.mime,
                        body,
                        Some((generated.rgba, (generated.width, generated.height))),
                        Some(generated.source),
                    )
                    .is_some()
                {
                    self.publish();
                }
            }
        }
    }

    fn fail_from_reader(&mut self) {
        let Some(transfer) = self.transfer.take() else {
            return;
        };
        if let Some(token) = transfer.timer_token {
            self.loop_handle.remove(token);
        }
        transfer.offer.destroy();
    }

    fn cancel_transfer(&mut self) {
        let Some(transfer) = self.transfer.take() else {
            return;
        };
        if let Some(token) = transfer.reader_token {
            self.loop_handle.remove(token);
        }
        if let Some(token) = transfer.timer_token {
            self.loop_handle.remove(token);
        }
        transfer.offer.destroy();
    }

    fn transfer_timed_out(&mut self) {
        let Some(transfer) = self.transfer.take() else {
            return;
        };
        if let Some(token) = transfer.reader_token {
            self.loop_handle.remove(token);
        }
        transfer.offer.destroy();
    }

    fn on_source_send(&mut self, data: &SourceData, mime: &str, fd: OwnedFd) {
        let body = data
            .flavors
            .lock()
            .ok()
            .and_then(|flavors| {
                flavors
                    .iter()
                    .find(|(known, _)| known.eq_ignore_ascii_case(mime))
                    .map(|(_, body)| Arc::clone(body))
            })
            .unwrap_or_else(|| Arc::from(Vec::<u8>::new()));

        let writer = PipeWriter::from(fd);
        if let Err(error) = set_nonblocking(writer.as_fd()) {
            eprintln!("clip-vault: could not make write pipe non-blocking: {error}");
            return;
        }

        let mut outgoing = Outgoing { body, offset: 0 };
        match outgoing.pump(&writer) {
            WriteStep::Finished | WriteStep::Abandoned => return,
            WriteStep::Writing => {}
        }

        while self.outgoing.len() >= MAX_OUTGOING_TRANSFERS {
            let oldest_id = self.outgoing[0].id;
            self.finish_outgoing(oldest_id);
        }

        let transfer_id = self.next_outgoing_id;
        self.next_outgoing_id = self.next_outgoing_id.wrapping_add(1);

        let pipe = OutgoingPipe {
            writer,
            outgoing: RefCell::new(outgoing),
        };
        let writer_token = match self.loop_handle.insert_source(
            Generic::new(pipe, Interest::WRITE, Mode::Level),
            move |_, pipe, runtime: &mut Runtime| {
                let step = {
                    let mut outgoing = pipe.outgoing.borrow_mut();
                    outgoing.pump(&pipe.writer)
                };
                match step {
                    WriteStep::Writing => Ok(PostAction::Continue),
                    WriteStep::Finished | WriteStep::Abandoned => {
                        runtime.finish_outgoing(transfer_id);
                        Ok(PostAction::Remove)
                    }
                }
            },
        ) {
            Ok(token) => token,
            Err(error) => {
                eprintln!("clip-vault: could not finish serving clipboard: {error}");
                return;
            }
        };

        let timer_token = self
            .loop_handle
            .insert_source(Timer::from_duration(TRANSFER_TIMEOUT), move |_, (), runtime: &mut Runtime| {
                runtime.finish_outgoing(transfer_id);
                TimeoutAction::Drop
            })
            .ok();

        self.outgoing.push(OutgoingTransfer {
            id: transfer_id,
            writer_token: Some(writer_token),
            timer_token,
        });
    }

    fn on_source_cancelled(&mut self, id: &ObjectId) {
        if self.source.as_ref().is_some_and(|source| source.is(id))
            && let Some(source) = self.source.take()
        {
            source.destroy();
            self.owned = None;
        }
    }
}

struct Incoming {
    reader: PipeReader,
    buffer: RefCell<Vec<u8>>,
}

impl AsFd for Incoming {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.reader.as_fd()
    }
}

struct Outgoing {
    body: Arc<[u8]>,
    offset: usize,
}

enum WriteStep {
    Writing,
    Finished,
    Abandoned,
}

impl Outgoing {
    fn pump(&mut self, writer: &PipeWriter) -> WriteStep {
        let mut sent = 0usize;
        while self.offset < self.body.len() && sent < WRITE_BURST {
            let end = (self.offset + TRANSFER_CHUNK).min(self.body.len());
            match (&mut &*writer).write(&self.body[self.offset..end]) {
                Ok(0) => return WriteStep::Abandoned,
                Ok(written) => {
                    self.offset += written;
                    sent += written;
                }
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    return WriteStep::Writing;
                }
                Err(_) => return WriteStep::Abandoned,
            }
        }

        if self.offset >= self.body.len() {
            WriteStep::Finished
        } else {
            WriteStep::Writing
        }
    }
}

struct OutgoingPipe {
    writer: PipeWriter,
    outgoing: RefCell<Outgoing>,
}

impl AsFd for OutgoingPipe {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.writer.as_fd()
    }
}

enum ReadStep {
    Reading,
    Finished,
    TooLarge,
    Failed(std::io::Error),
}

fn pump_reader(reader: &PipeReader, buffer: &mut Vec<u8>, limit: usize) -> ReadStep {
    let mut taken = 0usize;
    loop {
        if buffer.len() > limit {
            return ReadStep::TooLarge;
        }
        if taken >= TRANSFER_BURST {
            return ReadStep::Reading;
        }

        let start = buffer.len();
        let wanted = if start == limit {
            1
        } else {
            TRANSFER_CHUNK.min(limit - start)
        };
        buffer.resize(start + wanted, 0);

        match (&mut &*reader).read(&mut buffer[start..]) {
            Ok(0) => {
                buffer.truncate(start);
                return ReadStep::Finished;
            }
            Ok(read) => {
                buffer.truncate(start + read);
                if buffer.len() > limit {
                    return ReadStep::TooLarge;
                }
                taken += read;
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {
                buffer.truncate(start);
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                buffer.truncate(start);
                return ReadStep::Reading;
            }
            Err(error) => {
                buffer.truncate(start);
                return ReadStep::Failed(error);
            }
        }
    }
}

fn set_nonblocking(fd: BorrowedFd<'_>) -> rustix::io::Result<()> {
    let flags = fcntl_getfl(fd)?;
    fcntl_setfl(fd, flags | OFlags::NONBLOCK)
}

fn run(snapshot_tx: watch::Sender<Arc<Snapshot>>, command_rx: Channel<ClipCommand>) {
    let mut event_loop: EventLoop<'static, Runtime> = match EventLoop::try_new() {
        Ok(event_loop) => event_loop,
        Err(error) => {
            unavailable(&snapshot_tx, format!("event loop: {error}"));
            return;
        }
    };

    let connection = match connect() {
        Ok(connection) => connection,
        Err(error) => {
            unavailable(&snapshot_tx, error);
            return;
        }
    };

    let (globals, queue) = match registry_queue_init::<Runtime>(&connection) {
        Ok(pair) => pair,
        Err(error) => {
            unavailable(&snapshot_tx, format!("Wayland registry: {error}"));
            return;
        }
    };
    let qh = queue.handle();

    let manager = match Manager::bind(&globals, &qh) {
        Ok(manager) => manager,
        Err(error) => {
            unavailable(&snapshot_tx, error);
            return;
        }
    };
    let seat = match globals.bind::<wl_seat::WlSeat, _, _>(&qh, 1..=9, ()) {
        Ok(seat) => seat,
        Err(error) => {
            unavailable(&snapshot_tx, format!("Wayland seat: {error}"));
            return;
        }
    };
    let device = manager.get_data_device(&seat, &qh);

    let handle = event_loop.handle();
    let signal = event_loop.get_signal();
    if let Err(error) = WaylandSource::new(connection.clone(), queue).insert(handle.clone()) {
        unavailable(&snapshot_tx, format!("Wayland event source: {error}"));
        return;
    }

    let mut runtime = Runtime {
        history: History::default(),
        snapshot_tx,
        revision: 0,
        toggle_count: 0,
        error: None,
        loop_handle: handle,
        signal,
        connection,
        qh,
        manager,
        device,
        source: None,
        owned: None,
        transfer: None,
        next_outgoing_id: 0,
        outgoing: Vec::new(),
    };

    let commands = runtime.loop_handle.insert_source(
        command_rx,
        |event, (), runtime: &mut Runtime| match event {
            ChannelEvent::Msg(command) => runtime.on_command(command),
            ChannelEvent::Closed => runtime.signal.stop(),
        },
    );
    if let Err(error) = commands {
        unavailable(&runtime.snapshot_tx, format!("command channel: {error}"));
        return;
    }

    runtime.publish();

    if let Some(listener) = crate::control::Listener::open() {
        let registered = runtime.loop_handle.insert_source(
            Generic::new(listener, Interest::READ, Mode::Level),
            |_, listener, runtime: &mut Runtime| match listener.receive() {
                Some(toggled) => {
                    if toggled {
                        runtime.on_toggle();
                    }
                    Ok(PostAction::Continue)
                }
                None => Ok(PostAction::Remove),
            },
        );
        if let Err(error) = registered {
            eprintln!("clip-vault: could not watch control socket: {error}");
        }
    }

    crate::shortcut::register_once();

    if let Err(error) = event_loop.run(None, &mut runtime, |_| {}) {
        eprintln!("clip-vault: capture event loop stopped: {error}");
        runtime.error = Some(format!("Wayland disconnected: {error}"));
        runtime.publish();
    }
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for Runtime {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

wayland_client::delegate_noop!(Runtime: ignore wl_seat::WlSeat);
wayland_client::delegate_noop!(Runtime: ExtDataControlManagerV1);
wayland_client::delegate_noop!(Runtime: ZwlrDataControlManagerV1);

impl Dispatch<ExtDataControlDeviceV1, ()> for Runtime {
    event_created_child!(Runtime, ExtDataControlDeviceV1, [
        0 => (ExtDataControlOfferV1, OfferData::default())
    ]);

    fn event(
        state: &mut Self,
        _: &ExtDataControlDeviceV1,
        event: ext_data_control_device_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            ext_data_control_device_v1::Event::DataOffer { .. } => {}
            ext_data_control_device_v1::Event::Selection { id } => {
                state.on_selection(id.map(Offer::Ext));
            }
            ext_data_control_device_v1::Event::Finished => state.on_device_finished(),
            _ => {}
        }
    }
}

impl Dispatch<ExtDataControlOfferV1, OfferData> for Runtime {
    fn event(
        _: &mut Self,
        _: &ExtDataControlOfferV1,
        event: ext_data_control_offer_v1::Event,
        data: &OfferData,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let ext_data_control_offer_v1::Event::Offer { mime_type } = event
            && let Ok(mut mimes) = data.mimes.lock()
        {
            mimes.push(mime_type);
        }
    }
}

impl Dispatch<ExtDataControlSourceV1, SourceData> for Runtime {
    fn event(
        state: &mut Self,
        source: &ExtDataControlSourceV1,
        event: ext_data_control_source_v1::Event,
        data: &SourceData,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            ext_data_control_source_v1::Event::Send { mime_type, fd } => {
                state.on_source_send(data, &mime_type, fd);
            }
            ext_data_control_source_v1::Event::Cancelled => {
                state.on_source_cancelled(&source.id());
            }
            _ => {}
        }
    }
}

impl Dispatch<ZwlrDataControlDeviceV1, ()> for Runtime {
    event_created_child!(Runtime, ZwlrDataControlDeviceV1, [
        0 => (ZwlrDataControlOfferV1, OfferData::default())
    ]);

    fn event(
        state: &mut Self,
        _: &ZwlrDataControlDeviceV1,
        event: zwlr_data_control_device_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_data_control_device_v1::Event::DataOffer { .. } => {}
            zwlr_data_control_device_v1::Event::Selection { id } => {
                state.on_selection(id.map(Offer::Wlr));
            }
            zwlr_data_control_device_v1::Event::Finished => state.on_device_finished(),
            _ => {}
        }
    }
}

impl Dispatch<ZwlrDataControlOfferV1, OfferData> for Runtime {
    fn event(
        _: &mut Self,
        _: &ZwlrDataControlOfferV1,
        event: zwlr_data_control_offer_v1::Event,
        data: &OfferData,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zwlr_data_control_offer_v1::Event::Offer { mime_type } = event
            && let Ok(mut mimes) = data.mimes.lock()
        {
            mimes.push(mime_type);
        }
    }
}

impl Dispatch<ZwlrDataControlSourceV1, SourceData> for Runtime {
    fn event(
        state: &mut Self,
        source: &ZwlrDataControlSourceV1,
        event: zwlr_data_control_source_v1::Event,
        data: &SourceData,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_data_control_source_v1::Event::Send { mime_type, fd } => {
                state.on_source_send(data, &mime_type, fd);
            }
            zwlr_data_control_source_v1::Event::Cancelled => {
                state.on_source_cancelled(&source.id());
            }
            _ => {}
        }
    }
}
