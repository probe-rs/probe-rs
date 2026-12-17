use std::{
    any::Any,
    collections::HashMap,
    io::Write,
    marker::PhantomData,
    ops::{Deref, DerefMut},
    path::Path,
    sync::{
        Arc, Weak,
        atomic::{AtomicU64, Ordering},
        mpsc::{Receiver, SyncSender, sync_channel},
    },
};

use anyhow::Context as _;
use probe_rs::config::Registry;
use probe_rs_rpc::host_calls::HostReply;
use tempfile::NamedTempFile;
use tokio::sync::{Mutex, mpsc};
use tokio_util::sync::CancellationToken;

use crate::rpc::functions::{rtt_client::RttDownStream, write_queue::Streams};

pub use probe_rs_rpc::{FlashLoader, Key, RttClient, Session, TempFileHandle};

pub trait ObjectMarker: 'static {
    type Object: Any + Send;
}

pub struct SessionEntry {
    pub session: probe_rs::Session,
    // Fields drop in order. The serial port must close before the lease hands the probe to
    // the next client, which opens the port again.
    pub _target_serial: Option<SharedTargetSerial>,
    pub _lease: probe_broker::ProbeLease,
}

/// A serial port to the target that more than one task uses.
pub type SharedTargetSerial = Arc<dyn probe_rs::probe::target_serial::TargetSerial>;
type WeakTargetSerial = Weak<dyn probe_rs::probe::target_serial::TargetSerial>;

impl Deref for SessionEntry {
    type Target = probe_rs::Session;

    fn deref(&self) -> &Self::Target {
        &self.session
    }
}

impl DerefMut for SessionEntry {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.session
    }
}

impl ObjectMarker for Session {
    type Object = SessionEntry;
}

impl ObjectMarker for FlashLoader {
    type Object = probe_rs::flashing::FlashLoader;
}

impl ObjectMarker for RttClient {
    type Object = crate::util::rtt::client::RttClient;
}

pub mod debug_state;
pub mod functions;
pub mod probe_broker;
pub mod svd;
pub mod utils;

#[cfg(test)]
mod client_tests;

pub(crate) struct ObjectStorage {
    storage: HashMap<u64, Arc<Mutex<dyn Any + Send>>>,
}

pub(crate) struct ObjectStorageSlot<T: Any + Send> {
    obj: Arc<Mutex<dyn Any + Send>>,
    _type: PhantomData<fn() -> T>,
}

impl<T: Any + Send> ObjectStorageSlot<T> {
    pub async fn get(&self) -> impl DerefMut<Target = T> + Send + use<T> {
        let guard = self.obj.clone().lock_owned().await;
        tokio::sync::OwnedMutexGuard::map(guard, |e: &mut (dyn Any + Send)| {
            e.downcast_mut::<T>().unwrap()
        })
    }

    /// Blocking variant of [`ObjectStorageSlot::get`]; only use in synchronous contexts.
    pub fn get_blocking(&self) -> impl DerefMut<Target = T> + Send + use<T> {
        let guard = self.obj.clone().blocking_lock_owned();
        tokio::sync::OwnedMutexGuard::map(guard, |e: &mut (dyn Any + Send)| {
            e.downcast_mut::<T>().unwrap()
        })
    }
}

impl ObjectStorage {
    fn new() -> Self {
        Self {
            storage: HashMap::new(),
        }
    }

    pub fn store_object<M: ObjectMarker>(&mut self, obj: M::Object) -> Key<M> {
        let key = Key::new();
        self.storage.insert(key.id(), Arc::new(Mutex::new(obj)));
        key
    }

    /// Ensures locks on `ObjectStorage` are held for as short a time as possible.
    pub fn cell<M: ObjectMarker>(&self, key: Key<M>) -> ObjectStorageSlot<M::Object> {
        let obj = self.storage.get(&key.id()).unwrap();
        ObjectStorageSlot {
            obj: obj.clone(),
            _type: PhantomData,
        }
    }
}

/// Where a reply to a host call goes. `None` while no call accepts replies.
type HostReplySlot = Arc<parking_lot::Mutex<Option<SyncSender<HostReply>>>>;

/// Receives the replies to host calls. Dropping it stops the delivery.
pub struct HostReplies {
    slot: HostReplySlot,
    next_id: Arc<AtomicU64>,
    receiver: Receiver<HostReply>,
}

impl HostReplies {
    pub fn receiver(&self) -> &Receiver<HostReply> {
        &self.receiver
    }

    /// Returns the id for the next call. It is unique on the connection.
    pub fn next_id(&self) -> u64 {
        self.next_id.fetch_add(1, Ordering::Relaxed)
    }
}

impl Drop for HostReplies {
    fn drop(&mut self) {
        *self.slot.lock() = None;
    }
}

/// A file that the client uploaded.
struct Upload {
    file: NamedTempFile,
    size: u64,
}

/// State associated with a single connection.
#[derive(Clone)]
pub struct ConnectionState {
    /// Generic object storage.
    object_storage: Arc<Mutex<ObjectStorage>>,
    registry: Arc<Mutex<Registry>>,
    /// Server-owned debug state (cached `DebugInfo` + per-core `VariableCache`),
    /// keyed by session. Populated by the rich stack-trace endpoint and consumed
    /// by the server-side scopes/variables endpoints.
    debug_states: Arc<Mutex<HashMap<Key<Session>, crate::rpc::debug_state::ServerDebugState>>>,
    /// The serial ports to the target, keyed by session. They are here as well as in the
    /// session, so that their users do not wait for the session lock. The session owns them.
    target_serials: Arc<parking_lot::Mutex<HashMap<Key<Session>, WeakTargetSerial>>>,
    host_replies: HostReplySlot,
    next_host_call_id: Arc<AtomicU64>,
    /// The files that the client uploaded and did not remove.
    uploads: Arc<parking_lot::Mutex<HashMap<Key<TempFileHandle>, Upload>>>,
    /// The RTT down channels that run loops write, keyed by RTT client.
    rtt_down: Streams<Key<RttClient>, RttDownStream>,
    /// The write queues of the serial ports that run loops write, keyed by session.
    serial_writes: Streams<Key<Session>, mpsc::Sender<Vec<u8>>>,
    token: CancellationToken,
}

impl ConnectionState {
    pub fn new() -> Self {
        Self {
            object_storage: Arc::new(Mutex::new(ObjectStorage::new())),
            registry: Arc::new(Mutex::new(Registry::from_builtin_families())),
            debug_states: Arc::new(Mutex::new(HashMap::new())),
            target_serials: Arc::new(parking_lot::Mutex::new(HashMap::new())),
            host_replies: Arc::new(parking_lot::Mutex::new(None)),
            next_host_call_id: Arc::new(AtomicU64::new(0)),
            uploads: Arc::new(parking_lot::Mutex::new(HashMap::new())),
            rtt_down: Streams::new(),
            serial_writes: Streams::new(),
            token: CancellationToken::new(),
        }
    }

    pub async fn store_object<M: ObjectMarker>(&mut self, obj: M::Object) -> Key<M> {
        self.object_storage.lock().await.store_object(obj)
    }

    pub async fn session(
        &self,
        sid: Key<Session>,
    ) -> impl DerefMut<Target = probe_rs::Session> + Send + use<> {
        // MUST be two separate statements so that the lock is released.
        let locked_cell = self.object_storage.lock().await.cell(sid);
        let guard = locked_cell.obj.clone().lock_owned().await;
        tokio::sync::OwnedMutexGuard::map(guard, |e: &mut (dyn Any + Send)| {
            &mut e.downcast_mut::<SessionEntry>().unwrap().session
        })
    }

    pub async fn object_mut<M: ObjectMarker>(
        &self,
        key: Key<M>,
    ) -> impl DerefMut<Target = M::Object> + Send + use<M> {
        // MUST be two separate statements so that the lock is released.
        let locked_cell = self.object_storage.lock().await.cell(key);
        locked_cell.get().await
    }

    pub fn object_mut_blocking<M: ObjectMarker>(
        &self,
        key: Key<M>,
    ) -> impl DerefMut<Target = M::Object> + Send + use<M> {
        // MUST be two separate statements so that the lock is released.
        let locked_cell = self.object_storage.blocking_lock().cell(key);
        locked_cell.get_blocking()
    }

    pub async fn set_session(
        &self,
        session: probe_rs::Session,
        target_serial: Option<SharedTargetSerial>,
        lease: probe_broker::ProbeLease,
    ) -> Key<Session> {
        let weak_serial = target_serial.as_ref().map(Arc::downgrade);
        let sid = self.object_storage.lock().await.store_object(SessionEntry {
            session,
            _target_serial: target_serial,
            _lease: lease,
        });
        if let Some(weak_serial) = weak_serial {
            self.target_serials.lock().insert(sid, weak_serial);
        }
        sid
    }

    /// Returns the serial port to the target of a session.
    pub fn target_serial(&self, sid: Key<Session>) -> Option<SharedTargetSerial> {
        self.target_serials.lock().get(&sid)?.upgrade()
    }

    /// Starts to accept replies to host calls, for the duration of a monitor or test call.
    ///
    /// A connection has one client that answers host calls, so only one call at a time can use
    /// them.
    pub fn host_replies(&self) -> anyhow::Result<HostReplies> {
        let mut slot = self.host_replies.lock();
        if slot.is_some() {
            anyhow::bail!("Another monitor or test call of this connection uses semihosting files");
        }
        // Each core has at most one call. Room for more stops a stale reply from taking its place.
        let (sender, receiver) = sync_channel(64);
        *slot = Some(sender);
        Ok(HostReplies {
            slot: self.host_replies.clone(),
            next_id: self.next_host_call_id.clone(),
            receiver,
        })
    }

    /// Passes a reply to the running monitor or test call. This never blocks.
    pub fn deliver_host_reply(&self, reply: HostReply) {
        if let Some(sender) = &*self.host_replies.lock() {
            _ = sender.try_send(reply);
        }
    }

    /// Keeps `file` until the client removes it or disconnects, if the client has fewer than
    /// `max_uploads` uploaded files.
    pub fn add_upload(
        &self,
        file: NamedTempFile,
        max_uploads: usize,
    ) -> anyhow::Result<Key<TempFileHandle>> {
        let mut uploads = self.uploads.lock();
        if uploads.len() >= max_uploads {
            anyhow::bail!(
                "The client has as many uploaded files as the `max_uploads` of the server, which \
                is {max_uploads}"
            );
        }
        let key = Key::new();
        uploads.insert(key, Upload { file, size: 0 });
        Ok(key)
    }

    /// Appends `data` to an uploaded file, if all uploads together stay within `max_upload_size`
    /// bytes.
    pub fn append_to_upload(
        &self,
        key: Key<TempFileHandle>,
        data: &[u8],
        max_upload_size: u64,
    ) -> anyhow::Result<()> {
        let mut uploads = self.uploads.lock();
        let used: u64 = uploads.values().map(|upload| upload.size).sum();
        let upload = uploads
            .get_mut(&key)
            .context("The uploaded file does not exist")?;

        let size = data.len() as u64;
        if used + size > max_upload_size {
            anyhow::bail!(
                "The uploaded files need more than the `max_upload_size` of the server, which is \
                {max_upload_size} bytes"
            );
        }

        // A failed write can still use disk space.
        upload.size += size;
        upload
            .file
            .write_all(data)
            .context("Failed to write temporary file")
    }

    /// Deletes an uploaded file. The server refuses its path from now on.
    pub fn remove_upload(&self, key: Key<TempFileHandle>) -> anyhow::Result<()> {
        let upload = self.uploads.lock().remove(&key);
        upload
            .context("The uploaded file does not exist")?
            .file
            .close()
            .context("Failed to delete temporary file")
    }

    /// Returns `true` if the client uploaded the file at `path` and did not remove it.
    pub fn is_upload(&self, path: &str) -> bool {
        self.uploads
            .lock()
            .values()
            .any(|upload| upload.file.path() == Path::new(path))
    }

    pub fn shared_session(&self, sid: Key<Session>) -> SessionState<'_> {
        SessionState {
            object_storage: self.object_storage.as_ref(),
            session: sid,
        }
    }
}

/// A shared handle for the [`Session`].
#[derive(Clone)]
pub struct SessionState<'a> {
    object_storage: &'a Mutex<ObjectStorage>,
    session: Key<Session>,
}

impl SessionState<'_> {
    /// Blocks while other users hold the underlying storage.
    pub fn object_storage(&self) -> impl DerefMut<Target = ObjectStorage> + Send + use<'_> {
        self.object_storage.blocking_lock()
    }

    /// Blocks while other users hold the session.
    pub fn session_blocking(&self) -> impl DerefMut<Target = probe_rs::Session> + Send + use<> {
        let obj_cell = self.object_storage().cell(self.session);
        let guard = obj_cell.obj.clone().blocking_lock_owned();
        tokio::sync::OwnedMutexGuard::map(guard, |e: &mut (dyn Any + Send)| {
            &mut e.downcast_mut::<SessionEntry>().unwrap().session
        })
    }
}
