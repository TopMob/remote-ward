//! Windows H.264 and HEVC encoding. Keep all Media Foundation objects in one MTA.
//! A staging texture provides packed NV12 even on devices without a DXGI manager.
use crate::{EncodeError, Encoder, EncoderFactory, InputFormat, Settings};
use core_protocol::VideoCodec;
use std::{
    collections::VecDeque,
    ffi::c_void,
    mem::ManuallyDrop,
    sync::{
        atomic::{AtomicU32, AtomicUsize, Ordering},
        mpsc, Arc, Condvar, Mutex, OnceLock,
    },
    thread,
    time::{Duration, Instant},
};
use windows::{
    core::{IUnknown, Interface, GUID, HRESULT, VARIANT},
    Win32::{
        Foundation::{E_NOINTERFACE, E_POINTER, S_OK},
        Graphics::{
            Direct3D11::*,
            Dxgi::{Common::*, IDXGIDevice, DXGI_ERROR_WAS_STILL_DRAWING},
        },
        Media::MediaFoundation::*,
        System::Com::*,
    },
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Factory {
    Hardware,
    Software,
    Dxgi,
}

type Result<T> = std::result::Result<T, EncodeError>;

enum Reply {
    Frame {
        bytes: Vec<u8>,
        key: bool,
        drained: bool,
    },
    NeedMoreInput(Vec<u8>),
    Error(EncodeError),
}

type Answer = Result<(Vec<u8>, bool)>;

const MAX_WORKERS: usize = 4;
const MAX_ALIGNMENT_BYTES: u32 = 65_536;
const MIN_VBV_BYTES: u64 = 16_384;
const MAX_EVENT_DRAIN_BATCH: usize = 64;
const MAX_READY_OUTPUTS: usize = 8;
const MAX_STALE_REFRESH_OUTPUTS: usize = 16;
const MAX_SYNC_OUTPUT_PULLS: usize = 8;
const EVENT_WAIT_TIMEOUT: Duration = Duration::from_millis(500);
const HANDLE_DROP_WAIT: Duration = Duration::from_millis(150);
const RATE_REOPEN_COOLDOWN: Duration = Duration::from_secs(2);
const QUALITY_VS_SPEED_FAST: u32 = 33;
const STAGING_RING_LEN: usize = 2;
const DXGI_POOL_CAPACITY: usize = 4;
const DXGI_POOL_MAX_LIVE: usize = 8;

mod bitstream;
mod rate;
use bitstream::{finish_unit, MAX_UNIT};

struct Request {
    scratch: Vec<u8>,
    input: ID3D11Texture2D,
    settings: Settings,
    refresh: bool,
}

fn try_acquire_worker(counter: &AtomicUsize, limit: usize) -> bool {
    if counter.fetch_add(1, Ordering::Relaxed) >= limit {
        counter.fetch_sub(1, Ordering::Relaxed);
        return false;
    }
    true
}

struct WorkerPermit;
static WORKERS: AtomicUsize = AtomicUsize::new(0);
impl WorkerPermit {
    fn acquire() -> Result<Self> {
        if !try_acquire_worker(&WORKERS, MAX_WORKERS) {
            return Err(EncodeError::Busy);
        }
        Ok(Self)
    }
}
impl Drop for WorkerPermit {
    fn drop(&mut self) {
        WORKERS.fetch_sub(1, Ordering::Relaxed);
    }
}

struct PendingResult(IMFAsyncResult);
// SAFETY: Media Foundation delivers async callbacks on its MTA work queue and the
// encoder worker executes in an MTA. Each IMFAsyncResult transfers once to EndGetEvent.
unsafe impl Send for PendingResult {}

struct EventInner {
    pending: VecDeque<PendingResult>,
    cancelled: bool,
    closed: bool,
}

struct EventState {
    inner: Mutex<EventInner>,
    wake: Condvar,
}

impl EventState {
    fn new() -> Self {
        Self {
            inner: Mutex::new(EventInner {
                pending: VecDeque::new(),
                cancelled: false,
                closed: false,
            }),
            wake: Condvar::new(),
        }
    }

    fn lock_inner(&self) -> std::sync::MutexGuard<'_, EventInner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn cancel(&self) {
        let mut inner = self.lock_inner();
        inner.cancelled = true;
        drop(inner);
        self.wake.notify_all();
    }

    fn close(&self) {
        let mut inner = self.lock_inner();
        inner.closed = true;
        inner.pending.clear();
        drop(inner);
        self.wake.notify_all();
    }
}

#[derive(Default)]
struct CancelInner {
    cancelled: bool,
    active: Option<Arc<EventState>>,
}

struct CancelSignal(Mutex<CancelInner>);

impl CancelSignal {
    fn new() -> Self {
        Self(Mutex::new(CancelInner::default()))
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, CancelInner> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn is_cancelled(&self) -> bool {
        self.lock().cancelled
    }

    fn trigger(&self) {
        // Lock ordering is always CancelSignal -> EventState::inner.
        let mut guard = self.lock();
        guard.cancelled = true;
        if let Some(state) = guard.active.as_ref() {
            state.cancel();
        }
    }

    fn attach(&self, state: Arc<EventState>) {
        let mut guard = self.lock();
        if guard.cancelled {
            state.cancel();
        }
        guard.active = Some(state);
    }

    fn detach(&self) {
        self.lock().active = None;
    }
}

#[repr(C)]
struct EventCallback {
    vtable: *const IMFAsyncCallback_Vtbl,
    refs: AtomicU32,
    state: Arc<EventState>,
}

impl EventCallback {
    const VTABLE: IMFAsyncCallback_Vtbl = IMFAsyncCallback_Vtbl {
        base__: windows::core::IUnknown_Vtbl {
            QueryInterface: Self::query_interface,
            AddRef: Self::add_ref,
            Release: Self::release,
        },
        GetParameters: Self::get_parameters,
        Invoke: Self::invoke,
    };

    fn into_interface(state: Arc<EventState>) -> IMFAsyncCallback {
        let raw = Box::into_raw(Box::new(Self {
            vtable: &Self::VTABLE,
            refs: AtomicU32::new(1),
            state,
        }))
        .cast::<c_void>();
        // SAFETY: `raw` points to a heap-allocated `EventCallback` starting with
        // `IMFAsyncCallback_Vtbl` and holding one owned reference.
        unsafe { IMFAsyncCallback::from_raw(raw) }
    }

    unsafe extern "system" fn query_interface(
        this: *mut c_void,
        iid: *const GUID,
        interface: *mut *mut c_void,
    ) -> HRESULT {
        if interface.is_null() {
            return E_POINTER;
        }
        // SAFETY: `interface` was checked non-null above.
        unsafe { *interface = std::ptr::null_mut() };
        if iid.is_null() {
            return E_POINTER;
        }
        // SAFETY: `iid` was checked non-null above.
        let iid = unsafe { *iid };
        if iid == IUnknown::IID || iid == IMFAsyncCallback::IID {
            // SAFETY: `this` is a live `EventCallback` and `interface` is non-null.
            unsafe {
                Self::add_ref(this);
                *interface = this;
            }
            S_OK
        } else {
            E_NOINTERFACE
        }
    }

    unsafe extern "system" fn add_ref(this: *mut c_void) -> u32 {
        // SAFETY: COM guarantees `this` points to a live `EventCallback`.
        let cb = unsafe { &*(this.cast::<Self>()) };
        cb.refs.fetch_add(1, Ordering::Relaxed) + 1
    }

    unsafe extern "system" fn release(this: *mut c_void) -> u32 {
        // SAFETY: COM guarantees `this` points to a live `EventCallback`.
        let cb = unsafe { &*(this.cast::<Self>()) };
        let prev = cb.refs.fetch_sub(1, Ordering::Release);
        if prev == 1 {
            std::sync::atomic::fence(Ordering::Acquire);
            // SAFETY: Refcount reached zero with Acquire ordering; `this` was
            // allocated with `Box::into_raw` in `EventCallback::into_interface`.
            unsafe { drop(Box::from_raw(this.cast::<Self>())) };
            0
        } else {
            prev - 1
        }
    }

    unsafe extern "system" fn get_parameters(
        _this: *mut c_void,
        flags: *mut u32,
        queue: *mut u32,
    ) -> HRESULT {
        if flags.is_null() || queue.is_null() {
            return E_POINTER;
        }
        // SAFETY: Non-null output pointers validated above. `invoke` only enqueues
        // the result under an uncontended mutex and signals a condvar.
        unsafe {
            *flags = MFASYNC_FAST_IO_PROCESSING_CALLBACK;
            *queue = MFASYNC_CALLBACK_QUEUE_MULTITHREADED;
        }
        S_OK
    }

    unsafe extern "system" fn invoke(this: *mut c_void, result: *mut c_void) -> HRESULT {
        if result.is_null() {
            return E_POINTER;
        }
        // SAFETY: `this` is a live `EventCallback` and `result` is a borrowed
        // `IMFAsyncResult` owned by Media Foundation for the duration of this call.
        let cb = unsafe { &*(this.cast::<Self>()) };
        let Some(async_result) = (unsafe { IMFAsyncResult::from_raw_borrowed(&result) }) else {
            return E_POINTER;
        };
        let cloned = async_result.clone();
        let mut inner = cb.state.lock_inner();
        if !inner.cancelled && !inner.closed {
            inner.pending.push_back(PendingResult(cloned));
        }
        drop(inner);
        cb.state.wake.notify_all();
        S_OK
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TransformEvent {
    NeedInput,
    HaveOutput,
    DrainComplete,
    Other,
}

impl TransformEvent {
    fn from_kind(kind: i32) -> Self {
        if kind == METransformNeedInput.0 {
            Self::NeedInput
        } else if kind == METransformHaveOutput.0 {
            Self::HaveOutput
        } else if kind == METransformDrainComplete.0 {
            Self::DrainComplete
        } else {
            Self::Other
        }
    }
}

#[derive(Default)]
struct EventTracker {
    credits: usize,
    pending_outputs: usize,
    drain_complete: bool,
}

impl EventTracker {
    fn record(&mut self, event: TransformEvent) {
        match event {
            TransformEvent::NeedInput => {
                self.credits = self.credits.saturating_add(1);
            }
            TransformEvent::HaveOutput => {
                self.pending_outputs = self.pending_outputs.saturating_add(1);
            }
            TransformEvent::DrainComplete => {
                self.drain_complete = true;
            }
            TransformEvent::Other => {}
        }
    }

    fn take_credit(&mut self) -> bool {
        if self.credits > 0 {
            self.credits -= 1;
            true
        } else {
            false
        }
    }

    fn take_output(&mut self) -> bool {
        if self.pending_outputs > 0 {
            self.pending_outputs -= 1;
            true
        } else {
            false
        }
    }

    fn select_input_wait(&mut self) -> Option<InputWait> {
        if self.take_credit() {
            Some(InputWait::NeedInput)
        } else if self.take_output() {
            Some(InputWait::HaveOutput)
        } else {
            None
        }
    }

    fn select_output_wait(&mut self) -> Option<OutputWait> {
        if self.take_output() {
            Some(OutputWait::HaveOutput)
        } else if self.credits > 0 {
            // Leave the credit intact so the next submission consumes it.
            Some(OutputWait::NeedMoreInput)
        } else {
            None
        }
    }

    #[cfg(test)]
    fn take_drain_complete(&mut self) -> bool {
        std::mem::take(&mut self.drain_complete)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InputWait {
    NeedInput,
    HaveOutput,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OutputWait {
    HaveOutput,
    NeedMoreInput,
}

trait EventSource {
    /// # Safety
    /// Must be called on the owning MTA with no mutex held that `callback` acquires.
    unsafe fn begin_get_event(&self, callback: &IMFAsyncCallback) -> windows::core::Result<()>;
    /// # Safety
    /// `result` must originate from a matching `begin_get_event` call on this source.
    unsafe fn end_get_event(&self, result: &IMFAsyncResult)
        -> windows::core::Result<IMFMediaEvent>;
}

impl EventSource for IMFMediaEventGenerator {
    unsafe fn begin_get_event(&self, callback: &IMFAsyncCallback) -> windows::core::Result<()> {
        unsafe { self.BeginGetEvent(callback, None) }
    }

    unsafe fn end_get_event(
        &self,
        result: &IMFAsyncResult,
    ) -> windows::core::Result<IMFMediaEvent> {
        unsafe { self.EndGetEvent(result) }
    }
}

#[cfg(test)]
impl EventSource for IMFMediaEventQueue {
    unsafe fn begin_get_event(&self, callback: &IMFAsyncCallback) -> windows::core::Result<()> {
        unsafe { self.BeginGetEvent(callback, None) }
    }

    unsafe fn end_get_event(
        &self,
        result: &IMFAsyncResult,
    ) -> windows::core::Result<IMFMediaEvent> {
        unsafe { self.EndGetEvent(result) }
    }
}

struct EventBridge<G: EventSource = IMFMediaEventGenerator> {
    generator: G,
    callback: IMFAsyncCallback,
    state: Arc<EventState>,
    cancel: Arc<CancelSignal>,
    armed: bool,
    tracker: EventTracker,
}

impl<G: EventSource> EventBridge<G> {
    fn new(generator: G, cancel: Arc<CancelSignal>) -> Result<Self> {
        let state = Arc::new(EventState::new());
        cancel.attach(Arc::clone(&state));
        let callback = EventCallback::into_interface(Arc::clone(&state));
        let mut bridge = Self {
            generator,
            callback,
            state,
            cancel,
            armed: false,
            tracker: EventTracker::default(),
        };
        bridge.arm()?;
        Ok(bridge)
    }

    fn arm(&mut self) -> Result<()> {
        if self.armed {
            return Ok(());
        }
        {
            let inner = self.state.lock_inner();
            if inner.cancelled || inner.closed {
                return Err(EncodeError::WorkerStopped);
            }
        }
        // SAFETY: Called only on the worker MTA with no mutex held so synchronous
        // callback delivery inside BeginGetEvent cannot deadlock.
        match unsafe { self.generator.begin_get_event(&self.callback) } {
            Ok(()) => {
                self.armed = true;
                Ok(())
            }
            Err(e) if e.code() == MF_E_SHUTDOWN => {
                self.state.close();
                Err(EncodeError::WorkerStopped)
            }
            Err(e) => Err(e.into()),
        }
    }

    fn drain_ready(&mut self) -> Result<()> {
        for _ in 0..MAX_EVENT_DRAIN_BATCH {
            let pending = {
                let mut inner = self.state.lock_inner();
                if inner.cancelled || inner.closed {
                    return Err(EncodeError::WorkerStopped);
                }
                inner.pending.pop_front()
            };
            let Some(pending) = pending else {
                if !self.armed {
                    self.arm()?;
                }
                return Ok(());
            };
            self.armed = false;
            // SAFETY: Each PendingResult comes from a matching BeginGetEvent call
            // and is finalized once on the worker MTA with no mutex held.
            let event = match unsafe { self.generator.end_get_event(&pending.0) } {
                Ok(event) => event,
                Err(e) if e.code() == MF_E_SHUTDOWN => {
                    self.state.close();
                    return Err(EncodeError::WorkerStopped);
                }
                Err(e) => return Err(e.into()),
            };
            unsafe {
                event.GetStatus()?.ok()?;
                let kind = event.GetType()? as i32;
                self.tracker.record(TransformEvent::from_kind(kind));
            }
            self.arm()?;
        }
        Ok(())
    }

    fn wait_until<T>(
        &mut self,
        deadline: Instant,
        mut ready: impl FnMut(&mut EventTracker) -> Option<T>,
    ) -> Result<T> {
        loop {
            self.drain_ready()?;
            if let Some(value) = ready(&mut self.tracker) {
                return Ok(value);
            }
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return Err(EncodeError::Timeout("MFT event"));
            };
            if remaining.is_zero() {
                return Err(EncodeError::Timeout("MFT event"));
            }
            let inner = self.state.lock_inner();
            if inner.cancelled || inner.closed {
                return Err(EncodeError::WorkerStopped);
            }
            if !inner.pending.is_empty() {
                continue;
            }
            let (guard, timeout) = self
                .state
                .wake
                .wait_timeout(inner, remaining)
                .unwrap_or_else(|e| e.into_inner());
            if guard.cancelled || guard.closed {
                return Err(EncodeError::WorkerStopped);
            }
            if timeout.timed_out() && guard.pending.is_empty() {
                return Err(EncodeError::Timeout("MFT event"));
            }
        }
    }
}

impl<G: EventSource> Drop for EventBridge<G> {
    fn drop(&mut self) {
        self.state.close();
        self.cancel.detach();
    }
}

struct BufferLock<'a>(&'a IMFMediaBuffer);

impl<'a> BufferLock<'a> {
    fn lock(buffer: &'a IMFMediaBuffer) -> Result<(Self, *mut u8, usize, usize)> {
        let mut ptr = std::ptr::null_mut();
        let mut max_len = 0u32;
        let mut current_len = 0u32;
        // SAFETY: The guard borrows `buffer` and calls Unlock on drop after Lock succeeds.
        unsafe {
            buffer.Lock(&mut ptr, Some(&mut max_len), Some(&mut current_len))?;
        }
        let guard = Self(buffer);
        if ptr.is_null() {
            return Err(EncodeError::Unsupported("MFT returned null media buffer"));
        }
        let max_len = max_len as usize;
        let current_len = current_len as usize;
        if current_len > max_len {
            return Err(EncodeError::Unsupported(
                "MFT buffer length exceeds capacity",
            ));
        }
        Ok((guard, ptr, max_len, current_len))
    }
}

impl Drop for BufferLock<'_> {
    fn drop(&mut self) {
        // SAFETY: Constructed only after a matching IMFMediaBuffer::Lock succeeded.
        unsafe {
            let _ = self.0.Unlock();
        }
    }
}

fn map_read_with_fallback<T>(
    mut try_map: impl FnMut(u32) -> windows::core::Result<T>,
) -> Result<(T, bool)> {
    match try_map(D3D11_MAP_FLAG_DO_NOT_WAIT.0 as u32) {
        Ok(mapped) => Ok((mapped, false)),
        Err(e) if e.code() == DXGI_ERROR_WAS_STILL_DRAWING => Ok((try_map(0)?, true)),
        Err(e) => Err(e.into()),
    }
}

struct MappedRead<'a> {
    ctx: &'a ID3D11DeviceContext,
    resource: &'a ID3D11Texture2D,
    map: D3D11_MAPPED_SUBRESOURCE,
}

impl<'a> MappedRead<'a> {
    fn new_with_fallback(
        ctx: &'a ID3D11DeviceContext,
        resource: &'a ID3D11Texture2D,
    ) -> Result<(Self, bool)> {
        let (map, waited) = map_read_with_fallback(|flags| {
            let mut map = D3D11_MAPPED_SUBRESOURCE::default();
            // SAFETY: Read-only mapping of a staging texture created on `ctx`'s device.
            unsafe {
                ctx.Map(resource, 0, D3D11_MAP_READ, flags, Some(&mut map))?;
            }
            Ok(map)
        })?;
        Ok((Self { ctx, resource, map }, waited))
    }
}

impl Drop for MappedRead<'_> {
    fn drop(&mut self) {
        // SAFETY: Unmaps subresource 0 mapped by `MappedRead::new_with_fallback`.
        unsafe {
            self.ctx.Unmap(self.resource, 0);
        }
    }
}

struct StagingRing {
    slots: [ID3D11Texture2D; STAGING_RING_LEN],
    next: usize,
    waited_fallbacks: u64,
}

impl StagingRing {
    fn new(device: &ID3D11Device, size: (u32, u32)) -> Result<Self> {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: size.0,
            Height: size.1,
            Format: DXGI_FORMAT_NV12,
            ArraySize: 1,
            MipLevels: 1,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_STAGING,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            ..Default::default()
        };
        let create = || -> Result<ID3D11Texture2D> {
            let mut texture = None;
            // SAFETY: A read-only staging resource matching the NV12 input.
            unsafe {
                device.CreateTexture2D(&desc, None, Some(&mut texture))?;
            }
            texture.ok_or(EncodeError::DeviceLost)
        };
        Ok(Self {
            slots: [create()?, create()?],
            next: 0,
            waited_fallbacks: 0,
        })
    }

    fn copy_and_map<'a>(
        &'a mut self,
        ctx: &'a ID3D11DeviceContext,
        input: &ID3D11Texture2D,
    ) -> Result<(MappedRead<'a>, usize)> {
        let index = self.next;
        self.next = (self.next + 1) % self.slots.len();
        let slot = &self.slots[index];
        // SAFETY: Both textures are matching NV12 resources on `ctx`'s device.
        // Flush submits the copy before the non-blocking map attempt.
        unsafe {
            ctx.CopyResource(slot, input);
            ctx.Flush();
        }
        let (mapped, waited) = MappedRead::new_with_fallback(ctx, slot)?;
        if waited {
            self.waited_fallbacks = self.waited_fallbacks.saturating_add(1);
        }
        Ok((mapped, index))
    }
}

fn ensure_multithread_protected(device: &ID3D11Device) -> Result<ID3D11DeviceContext> {
    // SAFETY: Queries the device's immediate context and its multithread interface.
    unsafe {
        let context = device.GetImmediateContext()?;
        let multithread = context
            .cast::<ID3D11Multithread>()
            .map_err(|_| EncodeError::Unsupported("D3D11 multithread interface unavailable"))?;
        if !multithread.GetMultithreadProtected().as_bool() {
            return Err(EncodeError::Unsupported("unprotected D3D11 context"));
        }
        Ok(context)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct TextureKey {
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
}

impl TextureKey {
    fn from_desc(desc: &D3D11_TEXTURE2D_DESC) -> Self {
        Self {
            width: desc.Width,
            height: desc.Height,
            format: desc.Format,
        }
    }
}

struct DxgiPoolState {
    free: VecDeque<(TextureKey, ID3D11Texture2D)>,
    closed: bool,
}

struct DxgiPoolInner {
    state: Mutex<DxgiPoolState>,
    in_flight: AtomicUsize,
}

impl DxgiPoolInner {
    fn lock(&self) -> std::sync::MutexGuard<'_, DxgiPoolState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn return_texture(&self, key: TextureKey, texture: ID3D11Texture2D) {
        let mut state = self.lock();
        if !state.closed && state.free.len() < DXGI_POOL_CAPACITY {
            state.free.push_back((key, texture));
        }
    }
}

struct DxgiLease {
    pool: Arc<DxgiPoolInner>,
}

impl DxgiLease {
    fn try_acquire(pool: &Arc<DxgiPoolInner>, limit: usize) -> Result<Self> {
        if !try_acquire_worker(&pool.in_flight, limit) {
            return Err(EncodeError::Busy);
        }
        Ok(Self {
            pool: Arc::clone(pool),
        })
    }
}

impl Drop for DxgiLease {
    fn drop(&mut self) {
        self.pool.in_flight.fetch_sub(1, Ordering::Relaxed);
    }
}

fn is_uniquely_owned(texture: &ID3D11Texture2D) -> bool {
    // SAFETY: Temporarily increments and immediately decrements the COM reference
    // count of a live D3D11 texture to verify no external holder retains it.
    unsafe {
        let added = (texture.vtable().base__.base__.base__.AddRef)(texture.as_raw());
        let remaining = (texture.vtable().base__.base__.base__.Release)(texture.as_raw());
        added == 2 && remaining == 1
    }
}

#[repr(C)]
struct DxgiReturnCallback {
    vtable: *const IMFAsyncCallback_Vtbl,
    refs: AtomicU32,
    slot: Mutex<Option<(DxgiLease, TextureKey, ID3D11Texture2D)>>,
}

impl DxgiReturnCallback {
    const VTABLE: IMFAsyncCallback_Vtbl = IMFAsyncCallback_Vtbl {
        base__: windows::core::IUnknown_Vtbl {
            QueryInterface: Self::query_interface,
            AddRef: Self::add_ref,
            Release: Self::release,
        },
        GetParameters: Self::get_parameters,
        Invoke: Self::invoke,
    };

    fn into_interface(
        lease: DxgiLease,
        key: TextureKey,
        texture: ID3D11Texture2D,
    ) -> IMFAsyncCallback {
        let raw = Box::into_raw(Box::new(Self {
            vtable: &Self::VTABLE,
            refs: AtomicU32::new(1),
            slot: Mutex::new(Some((lease, key, texture))),
        }))
        .cast::<c_void>();
        // SAFETY: `raw` points to a heap-allocated `DxgiReturnCallback` starting with
        // `IMFAsyncCallback_Vtbl` and holding one owned reference.
        unsafe { IMFAsyncCallback::from_raw(raw) }
    }

    unsafe extern "system" fn query_interface(
        this: *mut c_void,
        iid: *const GUID,
        interface: *mut *mut c_void,
    ) -> HRESULT {
        if interface.is_null() {
            return E_POINTER;
        }
        // SAFETY: `interface` was checked non-null above.
        unsafe { *interface = std::ptr::null_mut() };
        if iid.is_null() {
            return E_POINTER;
        }
        // SAFETY: `iid` was checked non-null above.
        let iid = unsafe { *iid };
        if iid == IUnknown::IID || iid == IMFAsyncCallback::IID {
            // SAFETY: `this` is a live `DxgiReturnCallback` and `interface` is non-null.
            unsafe {
                Self::add_ref(this);
                *interface = this;
            }
            S_OK
        } else {
            E_NOINTERFACE
        }
    }

    unsafe extern "system" fn add_ref(this: *mut c_void) -> u32 {
        // SAFETY: COM guarantees `this` points to a live `DxgiReturnCallback`.
        let cb = unsafe { &*(this.cast::<Self>()) };
        cb.refs.fetch_add(1, Ordering::Relaxed) + 1
    }

    unsafe extern "system" fn release(this: *mut c_void) -> u32 {
        // SAFETY: COM guarantees `this` points to a live `DxgiReturnCallback`.
        let cb = unsafe { &*(this.cast::<Self>()) };
        let prev = cb.refs.fetch_sub(1, Ordering::Release);
        if prev == 1 {
            std::sync::atomic::fence(Ordering::Acquire);
            // SAFETY: Refcount reached zero with Acquire ordering; `this` was
            // allocated with `Box::into_raw` in `DxgiReturnCallback::into_interface`.
            unsafe { drop(Box::from_raw(this.cast::<Self>())) };
            0
        } else {
            prev - 1
        }
    }

    unsafe extern "system" fn get_parameters(
        _this: *mut c_void,
        flags: *mut u32,
        queue: *mut u32,
    ) -> HRESULT {
        if flags.is_null() || queue.is_null() {
            return E_POINTER;
        }
        // SAFETY: Non-null output pointers validated above.
        unsafe {
            *flags = MFASYNC_FAST_IO_PROCESSING_CALLBACK;
            *queue = MFASYNC_CALLBACK_QUEUE_MULTITHREADED;
        }
        S_OK
    }

    unsafe extern "system" fn invoke(this: *mut c_void, result: *mut c_void) -> HRESULT {
        // SAFETY: `this` is a live `DxgiReturnCallback`.
        let cb = unsafe { &*(this.cast::<Self>()) };
        let Some((lease, key, texture)) = cb.slot.lock().unwrap_or_else(|e| e.into_inner()).take()
        else {
            return S_OK;
        };
        let detached = !result.is_null()
            && (|| -> Option<()> {
                // SAFETY: `result` is a borrowed `IMFAsyncResult` owned by Media Foundation.
                let async_result = unsafe { IMFAsyncResult::from_raw_borrowed(&result) }?;
                let sample: IMFSample = unsafe { async_result.GetObject().ok()?.cast().ok()? };
                unsafe {
                    sample.RemoveAllBuffers().ok()?;
                }
                Some(())
            })()
            .is_some();
        if detached && is_uniquely_owned(&texture) {
            lease.pool.return_texture(key, texture);
        }
        drop(lease);
        S_OK
    }
}

struct DxgiSurfacePool {
    inner: Arc<DxgiPoolInner>,
}

impl DxgiSurfacePool {
    fn new() -> Self {
        Self {
            inner: Arc::new(DxgiPoolInner {
                state: Mutex::new(DxgiPoolState {
                    free: VecDeque::with_capacity(DXGI_POOL_CAPACITY),
                    closed: false,
                }),
                in_flight: AtomicUsize::new(0),
            }),
        }
    }

    fn acquire_texture(
        &self,
        device: &ID3D11Device,
        desc: &D3D11_TEXTURE2D_DESC,
    ) -> Result<(DxgiLease, ID3D11Texture2D)> {
        let lease = DxgiLease::try_acquire(&self.inner, DXGI_POOL_MAX_LIVE)?;
        let key = TextureKey::from_desc(desc);
        let reused = {
            let mut state = self.inner.lock();
            let mut found = None;
            while let Some((entry_key, tex)) = state.free.pop_front() {
                if entry_key == key {
                    found = Some(tex);
                    break;
                }
            }
            found
        };
        let texture = match reused {
            Some(tex) => tex,
            None => {
                let mut created = None;
                // SAFETY: Valid NV12 render-target texture descriptor on `device`.
                unsafe {
                    device.CreateTexture2D(desc, None, Some(&mut created))?;
                }
                created.ok_or(EncodeError::DeviceLost)?
            }
        };
        Ok((lease, texture))
    }

    fn checkout_sample(
        &self,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        source: &ID3D11Texture2D,
        packed_input_size: u32,
    ) -> Result<(IMFSample, IMFMediaBuffer)> {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: Reads descriptor metadata from the live source texture.
        unsafe {
            source.GetDesc(&mut desc);
        }
        desc.BindFlags = D3D11_BIND_RENDER_TARGET.0 as u32;
        desc.MiscFlags = 0;
        let key = TextureKey::from_desc(&desc);
        let (lease, owned) = self.acquire_texture(device, &desc)?;
        // SAFETY: Copies onto the owned texture on the protected immediate context
        // and flushes before creating the DXGI surface buffer so the MFT's device
        // context sees the completed copy.
        unsafe {
            context.CopyResource(&owned, source);
            context.Flush();
            let buffer = MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, &owned, 0, false)?;
            let max_len = buffer.GetMaxLength().unwrap_or(packed_input_size);
            buffer.SetCurrentLength(packed_input_size.min(max_len))?;
            let tracked = MFCreateTrackedSample()?;
            let sample: IMFSample = tracked.cast()?;
            sample.AddBuffer(&buffer)?;
            let callback = DxgiReturnCallback::into_interface(lease, key, owned);
            tracked.SetAllocator(&callback, None)?;
            Ok((sample, buffer))
        }
    }
}

impl Drop for DxgiSurfacePool {
    fn drop(&mut self) {
        let mut state = self.inner.lock();
        state.closed = true;
        state.free.clear();
    }
}

struct Handle {
    drained: bool,
    adapter: Arc<OnceLock<i64>>,
    cancel: Arc<CancelSignal>,
    done: mpsc::Receiver<()>,
    tx: Option<mpsc::SyncSender<Request>>,
    rx: mpsc::Receiver<Reply>,
    worker: Option<thread::JoinHandle<()>>,
    settings: Settings,
}

impl Drop for Handle {
    fn drop(&mut self) {
        self.cancel.trigger();
        self.tx.take();
        if self.worker.is_some() {
            let _ = self.done.recv_timeout(HANDLE_DROP_WAIT);
        }
        if let Some(t) = self.worker.take().filter(|t| t.is_finished()) {
            let _ = t.join();
        }
    }
}

fn output_format(codec: VideoCodec) -> (GUID, u32) {
    match codec {
        VideoCodec::H264 => (MFVideoFormat_H264, eAVEncH264VProfile_Main.0 as u32),
        VideoCodec::HEVC => (MFVideoFormat_HEVC, eAVEncH265VProfile_Main_420_8.0 as u32),
    }
}

fn alignment_mask(cb_alignment: u32) -> Result<u32> {
    if cb_alignment <= 1 {
        return Ok(0);
    }
    let aligned = cb_alignment
        .checked_next_power_of_two()
        .filter(|&v| v <= MAX_ALIGNMENT_BYTES)
        .ok_or(EncodeError::Unsupported("invalid MFT buffer alignment"))?;
    Ok(aligned - 1)
}

fn nv12_rows(height: u32) -> Result<usize> {
    let h =
        usize::try_from(height).map_err(|_| EncodeError::Unsupported("NV12 height overflow"))?;
    h.checked_add(h / 2)
        .ok_or(EncodeError::Unsupported("NV12 plane overflow"))
}

fn nv12_buffer_size(stride: u32, height: u32) -> Result<u32> {
    let rows = nv12_rows(height)?;
    let bytes = usize::try_from(stride)
        .ok()
        .and_then(|s| s.checked_mul(rows))
        .ok_or(EncodeError::Unsupported("NV12 buffer overflow"))?;
    u32::try_from(bytes).map_err(|_| EncodeError::Unsupported("NV12 buffer overflow"))
}

fn vbv_buffer_bytes(bitrate_kbps: u32, fps: u32) -> u32 {
    let bps = u64::from(bitrate_kbps).saturating_mul(1000);
    let two_frames = bps.saturating_mul(2) / (8 * u64::from(fps.max(1)));
    two_frames.clamp(MIN_VBV_BYTES, u32::MAX as u64) as u32
}

fn should_reopen_after_rate_error(
    old_kbps: u32,
    new_kbps: u32,
    retry_after: Option<Instant>,
    now: Instant,
) -> bool {
    let significant_drop = new_kbps < old_kbps && old_kbps - new_kbps >= old_kbps / 5;
    significant_drop || retry_after.is_none_or(|t| now >= t)
}

/// # Safety
/// `src` must be valid to read for `rows` rows of `width` bytes spaced by `src_pitch`.
/// `dst` must be valid to write for `dst_len` bytes and must not overlap `src`.
unsafe fn copy_nv12_planes(
    src: *const u8,
    src_pitch: usize,
    dst: *mut u8,
    dst_stride: usize,
    width: usize,
    height: u32,
    dst_len: usize,
) -> Result<()> {
    if src.is_null() || dst.is_null() || width == 0 || src_pitch < width || dst_stride < width {
        return Err(EncodeError::DeviceLost);
    }
    let rows = nv12_rows(height)?;
    let required = dst_stride
        .checked_mul(rows)
        .ok_or(EncodeError::Unsupported("NV12 buffer overflow"))?;
    if dst_len < required || required > isize::MAX as usize {
        return Err(EncodeError::Unsupported(
            "NV12 destination buffer too small",
        ));
    }
    let max_src_offset = (rows.saturating_sub(1))
        .checked_mul(src_pitch)
        .and_then(|off| off.checked_add(width))
        .ok_or(EncodeError::DeviceLost)?;
    if max_src_offset > isize::MAX as usize {
        return Err(EncodeError::DeviceLost);
    }
    // SAFETY: Bounds and non-null checks above guarantee valid, non-overlapping spans.
    unsafe {
        if src_pitch == width && dst_stride == width {
            std::ptr::copy_nonoverlapping(src, dst, required);
        } else {
            let pad = dst_stride - width;
            for row in 0..rows {
                let dst_row = dst.add(row * dst_stride);
                std::ptr::copy_nonoverlapping(src.add(row * src_pitch), dst_row, width);
                if pad > 0 {
                    std::ptr::write_bytes(dst_row.add(width), 0, pad);
                }
            }
        }
    }
    Ok(())
}

fn validate_settings(settings: Settings) -> Result<()> {
    if settings.fps == 0 || !(1..=u32::MAX / 1000).contains(&settings.bitrate_kbps) {
        return Err(EncodeError::Unsupported("invalid MFT rate"));
    }
    Ok(())
}

fn matches_nv12(desc: &D3D11_TEXTURE2D_DESC, size: (u32, u32)) -> bool {
    desc.Format == DXGI_FORMAT_NV12
        && (desc.Width, desc.Height) == size
        && desc.ArraySize == 1
        && desc.MipLevels == 1
        && desc.SampleDesc.Count == 1
}

fn shutdown_transform(transform: &IMFTransform) {
    // SAFETY: Calling Shutdown releases internal threads and hardware sessions
    // on asynchronous transforms once ownership is detached from IMFActivate.
    if let Ok(shutdown) = transform.cast::<IMFShutdown>() {
        unsafe {
            let _ = shutdown.Shutdown();
        }
    }
}

fn apply_rate_control(api: &ICodecAPI, settings: Settings) {
    let bps = settings.bitrate_kbps * 1000;
    let vbv_bytes = vbv_buffer_bytes(settings.bitrate_kbps, settings.fps);
    // SAFETY: Called on the worker MTA with matching VT_UI4 VARIANT values.
    unsafe {
        if api
            .SetValue(
                &CODECAPI_AVEncCommonRateControlMode,
                &VARIANT::from(eAVEncCommonRateControlMode_CBR.0 as u32),
            )
            .is_err()
        {
            let _ = api.SetValue(
                &CODECAPI_AVEncCommonRateControlMode,
                &VARIANT::from(eAVEncCommonRateControlMode_LowDelayVBR.0 as u32),
            );
        }
        let _ = api.SetValue(&CODECAPI_AVEncCommonMeanBitRate, &VARIANT::from(bps));
        let _ = api.SetValue(&CODECAPI_AVEncCommonMaxBitRate, &VARIANT::from(bps));
        let _ = api.SetValue(&CODECAPI_AVEncCommonBufferSize, &VARIANT::from(vbv_bytes));
    }
}

fn parse_default_stride(raw: u32, width: u32) -> Result<u32> {
    let signed = raw as i32;
    if signed < 0 {
        return Err(EncodeError::Unsupported("bottom-up NV12 stride"));
    }
    if raw < width {
        return Err(EncodeError::Unsupported("invalid MFT input stride"));
    }
    Ok(raw)
}

impl EncoderFactory for Factory {
    fn open(
        &self,
        device: &ID3D11Device,
        size: (u32, u32),
        format: InputFormat,
        settings: Settings,
    ) -> Result<Box<dyn Encoder<ID3D11Texture2D>>> {
        if (*self == Factory::Software && settings.codec != VideoCodec::H264)
            || format != InputFormat::Nv12
        {
            return Err(EncodeError::EncoderNotFound(settings.codec));
        }
        if !core_protocol::valid_stream_size(size.0, size.1) {
            return Err(EncodeError::Unsupported("invalid NV12 dimensions"));
        }
        validate_settings(settings)?;
        if *self == Factory::Dxgi {
            let _ = ensure_multithread_protected(device)?;
        }
        let (tx, requests) = mpsc::sync_channel::<Request>(1);
        let (answers, rx) = mpsc::channel();
        let (done_tx, done) = mpsc::sync_channel(1);
        let cancel = Arc::new(CancelSignal::new());
        let worker_cancel = Arc::clone(&cancel);
        let device = device.clone();
        let mode = *self;
        let hardware = mode != Factory::Software;
        let permit = WorkerPermit::acquire()?;
        let adapter = Arc::new(OnceLock::new());
        let selected = adapter.clone();
        let worker = thread::Builder::new()
            .name(format!("mft-{:?}", settings.codec))
            .spawn(move || {
                let run = || -> Result<()> {
                    if worker_cancel.is_cancelled() {
                        return Err(EncodeError::WorkerStopped);
                    }
                    let _mf = Runtime::new()?;
                    let dxgi = (mode == Factory::Dxgi).then_some(&device);
                    let adapter = if settings.codec == VideoCodec::HEVC {
                        // SAFETY: The worker holds the capture device throughout enumeration.
                        let id = unsafe {
                            device
                                .cast::<IDXGIDevice>()?
                                .GetAdapter()?
                                .GetDesc()?
                                .AdapterLuid
                        };
                        Some((i64::from(id.HighPart) << 32) | i64::from(id.LowPart))
                    } else {
                        None
                    };
                    let mut codec = Some(Transform::open(
                        hardware,
                        size,
                        settings,
                        dxgi,
                        adapter,
                        &worker_cancel,
                    )?);
                    if let Some(luid) = codec.as_ref().and_then(|c| c.adapter) {
                        let _ = selected.set(luid);
                    }
                    let mut profile = std::env::var("REMOTE_WARD_MFT_PROFILE")
                        .is_ok_and(|v| v == "1")
                        .then(|| Vec::with_capacity(60));
                    let mut staging = if dxgi.is_none() {
                        if worker_cancel.is_cancelled() {
                            return Err(EncodeError::WorkerStopped);
                        }
                        Some(StagingRing::new(&device, size)?)
                    } else {
                        None
                    };
                    // SAFETY: The capture device is retained for the life of the worker.
                    let ctx = unsafe { device.GetImmediateContext()? };
                    let mut current = settings;
                    let mut feedback = rate::RateFeedback::default();
                    let mut rate_retry_after: Option<Instant> = None;
                    for job in requests {
                        if worker_cancel.is_cancelled() {
                            break;
                        }
                        let mut refresh = job.refresh;
                        let now = Instant::now();
                        let requested = if job.settings.fps != current.fps {
                            feedback = rate::RateFeedback::default();
                            job.settings
                        } else {
                            feedback.adjusted(job.settings)
                        };
                        if requested.fps != current.fps {
                            // Drop the previous transform before opening a replacement so two
                            // live encoder sessions never overlap in the driver.
                            drop(codec.take());
                            codec = Some(Transform::open(
                                hardware,
                                size,
                                requested,
                                dxgi,
                                adapter,
                                &worker_cancel,
                            )?);
                            current = requested;
                            rate_retry_after = None;
                            refresh = true;
                        } else if requested.bitrate_kbps != current.bitrate_kbps {
                            let rate_ok = codec
                                .as_ref()
                                .ok_or(EncodeError::WorkerStopped)?
                                .rate(requested)
                                .is_ok();
                            if rate_ok {
                                current.bitrate_kbps = requested.bitrate_kbps;
                                rate_retry_after = None;
                            } else if should_reopen_after_rate_error(
                                current.bitrate_kbps,
                                requested.bitrate_kbps,
                                rate_retry_after,
                                now,
                            ) {
                                drop(codec.take());
                                codec = Some(Transform::open(
                                    hardware,
                                    size,
                                    requested,
                                    dxgi,
                                    adapter,
                                    &worker_cancel,
                                )?);
                                current = requested;
                                rate_retry_after = Some(now + RATE_REOPEN_COOLDOWN);
                                refresh = true;
                            }
                        }
                        let active = codec.as_mut().ok_or(EncodeError::WorkerStopped)?;
                        // Copy the mapped NV12 planes straight into the MFT sample,
                        // respecting both source pitch and negotiated destination stride.
                        // Unmap before ProcessInput or any event wait.
                        let started = Instant::now();
                        let mut map_us = 0u64;
                        let mut copy_us = 0u64;
                        // SAFETY: The job retains its texture until the transform consumes it.
                        unsafe {
                            let mut input_desc = D3D11_TEXTURE2D_DESC::default();
                            job.input.GetDesc(&mut input_desc);
                            if !matches_nv12(&input_desc, size)
                                || job.input.GetDevice()?.as_raw() != device.as_raw()
                            {
                                return Err(EncodeError::DeviceLost);
                            }
                        }
                        let surface = dxgi.map(|_| &job.input);
                        let dst_stride = active.input_stride as usize;
                        let width = size.0 as usize;
                        let height = size.1;
                        let frame_result =
                            active.frame(refresh, job.scratch, surface, |dst, len| {
                                let ring = staging.as_mut().ok_or(EncodeError::DeviceLost)?;
                                let before_map = Instant::now();
                                let (mapped, _slot) = ring.copy_and_map(&ctx, &job.input)?;
                                let before_copy = Instant::now();
                                map_us = before_copy.duration_since(before_map).as_micros() as u64;
                                if mapped.map.RowPitch < size.0 || mapped.map.pData.is_null() {
                                    return Err(EncodeError::DeviceLost);
                                }
                                let src = mapped.map.pData.cast::<u8>();
                                let pitch = mapped.map.RowPitch as usize;
                                // SAFETY: `mapped` keeps `src` readable and `dst` is locked for
                                // `len` bytes by `BufferLock` with non-overlapping staging memory.
                                unsafe {
                                    copy_nv12_planes(
                                        src, pitch, dst, dst_stride, width, height, len,
                                    )?;
                                }
                                copy_us = before_copy.elapsed().as_micros() as u64;
                                Ok(())
                            });
                        let reply = match frame_result {
                            Ok((bytes, key)) => {
                                if hardware && requested.bitrate_kbps == current.bitrate_kbps {
                                    feedback.observe(Instant::now(), bytes.len(), job.settings);
                                }
                                let drained =
                                    active.in_flight == 0 && active.ready_outputs.is_empty();
                                Reply::Frame {
                                    bytes,
                                    key,
                                    drained,
                                }
                            }
                            Err(EncodeError::Busy) => Reply::NeedMoreInput(Vec::new()),
                            Err(e) => return Err(e),
                        };
                        if let Some(samples) = profile.as_mut() {
                            let other = (started.elapsed().as_micros() as u64)
                                .saturating_sub(map_us + copy_us);
                            samples.push([map_us, copy_us, other]);
                            if samples.len() == 60 {
                                let mut p95 = [0; 3];
                                for i in 0..3 {
                                    samples.sort_unstable_by_key(|s| s[i]);
                                    p95[i] = samples[56][i];
                                }
                                let waited_fallbacks =
                                    staging.as_ref().map_or(0, |r| r.waited_fallbacks);
                                tracing::info!(
                                    ?mode,
                                    codec = ?current.codec,
                                    budget_kbps = job.settings.bitrate_kbps,
                                    encoder_kbps = current.bitrate_kbps,
                                    map_us = p95[0],
                                    copy_us = p95[1],
                                    processing_us = p95[2],
                                    waited_fallbacks,
                                    "MFT p95 (60 frames)"
                                );
                                samples.clear();
                            }
                        }
                        if answers.send(reply).is_err() {
                            break;
                        }
                    }
                    Ok(())
                };
                if let Err(e) = run() {
                    let _ = answers.send(Reply::Error(e));
                }
                drop(permit);
                let _ = done_tx.send(());
            })
            .map_err(EncodeError::WorkerStart)?;
        Ok(Box::new(Handle {
            drained: false,
            adapter,
            cancel,
            done,
            tx: Some(tx),
            rx,
            worker: Some(worker),
            settings,
        }))
    }
}

impl Handle {
    fn receive(&mut self, timeout: Duration) -> Result<Reply> {
        match self.rx.recv_timeout(timeout) {
            Ok(reply) => Ok(reply),
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(EncodeError::WorkerStopped),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                self.cancel.trigger();
                self.tx.take();
                Err(EncodeError::Timeout("MFT worker response"))
            }
        }
    }
}

impl Encoder<ID3D11Texture2D> for Handle {
    fn can_resume(&self) -> bool {
        self.drained && self.tx.is_some()
    }

    fn adapter_luid(&self) -> Option<i64> {
        self.adapter.get().copied()
    }

    fn reconfigure(&mut self, s: Settings) -> Result<()> {
        if self.tx.is_none() {
            return Err(EncodeError::WorkerStopped);
        }
        if s.codec != self.settings.codec {
            return Err(EncodeError::Unsupported("codec change requires reopen"));
        }
        validate_settings(s)?;
        self.settings = s;
        Ok(())
    }

    fn encode(
        &mut self,
        input: &ID3D11Texture2D,
        refresh: bool,
        _: bool,
        bytes: &mut Vec<u8>,
    ) -> Result<(bool, u64)> {
        let now = Instant::now();
        self.drained = false;
        let sent = self
            .tx
            .as_ref()
            .ok_or(EncodeError::WorkerStopped)?
            .try_send(Request {
                scratch: std::mem::take(bytes),
                input: input.clone(),
                settings: self.settings,
                refresh,
            });
        match sent {
            Ok(()) => {}
            Err(mpsc::TrySendError::Full(req)) => {
                *bytes = req.scratch;
                return Err(EncodeError::Busy);
            }
            Err(mpsc::TrySendError::Disconnected(req)) => {
                *bytes = req.scratch;
            }
        }
        match self.receive(Duration::from_secs(2))? {
            Reply::Frame {
                bytes: mut output,
                key,
                drained,
            } => {
                self.drained = drained;
                std::mem::swap(bytes, &mut output);
                Ok((key, now.elapsed().as_micros() as u64))
            }
            Reply::NeedMoreInput(mut scratch) => {
                scratch.clear();
                std::mem::swap(bytes, &mut scratch);
                Err(EncodeError::Busy)
            }
            Reply::Error(e) => Err(e),
        }
    }
}

struct Runtime;
impl Runtime {
    fn new() -> Result<Self> {
        // SAFETY: Initializes COM MTA and Media Foundation on the owning thread.
        unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
            if let Err(e) = MFStartup(MF_VERSION, 0) {
                CoUninitialize();
                return Err(e.into());
            }
        }
        Ok(Self)
    }
}
impl Drop for Runtime {
    fn drop(&mut self) {
        // SAFETY: Balances the matching MFStartup and CoInitializeEx calls.
        unsafe {
            let _ = MFShutdown();
            CoUninitialize();
        }
    }
}

fn hardware_transforms(codec: VideoCodec, adapter: Option<i64>) -> Result<Vec<IMFActivate>> {
    let mut list = std::ptr::null_mut();
    let mut n = 0;
    let input = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: MFVideoFormat_NV12,
    };
    let output = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: output_format(codec).0,
    };
    // SAFETY: Both filters and the optional LUID blob remain valid during enumeration.
    // Move the activation references out before freeing the COM-allocated array.
    unsafe {
        let flags = MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER;
        if let Some(id) = adapter {
            let mut attrs = None;
            MFCreateAttributes(&mut attrs, 1)?;
            let attrs = attrs.ok_or(EncodeError::DeviceLost)?;
            attrs.SetBlob(&MFT_ENUM_ADAPTER_LUID, &id.to_le_bytes())?;
            MFTEnum2(
                MFT_CATEGORY_VIDEO_ENCODER,
                flags,
                Some(&input),
                Some(&output),
                &attrs,
                &mut list,
                &mut n,
            )?;
        } else {
            MFTEnumEx(
                MFT_CATEGORY_VIDEO_ENCODER,
                flags,
                Some(&input),
                Some(&output),
                &mut list,
                &mut n,
            )?;
        }
        if list.is_null() {
            return Ok(vec![]);
        }
        let result = std::slice::from_raw_parts_mut(list, n as usize)
            .iter_mut()
            .filter_map(Option::take)
            .collect();
        CoTaskMemFree(Some(list.cast()));
        Ok(result)
    }
}

struct Transform {
    codec: VideoCodec,
    adapter: Option<i64>,
    transform: IMFTransform,
    _manager: Option<IMFDXGIDeviceManager>,
    dxgi_context: Option<(ID3D11Device, ID3D11DeviceContext)>,
    dxgi_pool: Option<DxgiSurfacePool>,
    api: ICodecAPI,
    events: Option<EventBridge>,
    input: u32,
    output: u32,
    pts: i64,
    duration: i64,
    headers: Vec<u8>,
    size: u64,
    packed_input_size: u32,
    input_stride: u32,
    input_size: u32,
    input_info: MFT_INPUT_STREAM_INFO,
    in_flight: usize,
    ready_outputs: VecDeque<(Vec<u8>, bool)>,
    reusable: Option<(IMFSample, IMFMediaBuffer)>,
}

impl Transform {
    fn open(
        hardware: bool,
        size: (u32, u32),
        settings: Settings,
        device: Option<&ID3D11Device>,
        adapter: Option<i64>,
        cancel: &Arc<CancelSignal>,
    ) -> Result<Self> {
        if cancel.is_cancelled() {
            return Err(EncodeError::WorkerStopped);
        }
        if hardware {
            for activation in hardware_transforms(settings.codec, adapter)? {
                if cancel.is_cancelled() {
                    return Err(EncodeError::WorkerStopped);
                }
                // SAFETY: Activates candidate encoders in the worker MTA and shuts down
                // any candidate whose configuration fails before continuing enumeration.
                unsafe {
                    if let Ok(transform) = activation.ActivateObject::<IMFTransform>() {
                        match Self::configure(
                            transform.clone(),
                            size,
                            settings,
                            device,
                            Arc::clone(cancel),
                        ) {
                            Ok(mut codec) => {
                                let _ = activation.DetachObject();
                                codec.adapter = adapter;
                                let mut bytes = [0; 8];
                                let mut written = 0;
                                if adapter.is_none()
                                    && activation
                                        .GetBlob(
                                            &MFT_ENUM_ADAPTER_LUID,
                                            &mut bytes,
                                            Some(&mut written),
                                        )
                                        .is_ok()
                                    && written == 8
                                {
                                    codec.adapter = Some(i64::from_le_bytes(bytes));
                                }
                                return Ok(codec);
                            }
                            Err(_) => {
                                if activation.ShutdownObject().is_err() {
                                    shutdown_transform(&transform);
                                }
                            }
                        }
                    }
                }
            }
            return Err(EncodeError::EncoderNotFound(settings.codec));
        }
        if settings.codec != VideoCodec::H264 {
            return Err(EncodeError::EncoderNotFound(settings.codec));
        }
        // SAFETY: Creates the built-in Windows H.264 encoder MFT inside the worker MTA.
        let transform =
            unsafe { CoCreateInstance(&CLSID_MSH264EncoderMFT, None, CLSCTX_INPROC_SERVER)? };
        Self::configure(transform, size, settings, None, Arc::clone(cancel))
    }

    fn configure_output_type(
        t: &IMFTransform,
        output: u32,
        size: (u32, u32),
        s: Settings,
    ) -> Result<u32> {
        let (subtype, preferred_profile) = output_format(s.codec);
        let candidates: &[u32] = match s.codec {
            VideoCodec::H264 => &[preferred_profile, eAVEncH264VProfile_Base.0 as u32],
            VideoCodec::HEVC => &[preferred_profile],
        };
        let mut last_err = None;
        for &profile in candidates {
            // SAFETY: Builds a video output media type on the worker MTA.
            let result = unsafe {
                (|| -> windows::core::Result<()> {
                    let ty = MFCreateMediaType()?;
                    ty.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
                    ty.SetGUID(&MF_MT_SUBTYPE, &subtype)?;
                    ty.SetUINT64(&MF_MT_FRAME_SIZE, ((size.0 as u64) << 32) | size.1 as u64)?;
                    ty.SetUINT64(&MF_MT_FRAME_RATE, ((s.fps as u64) << 32) | 1)?;
                    ty.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, (1u64 << 32) | 1)?;
                    ty.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
                    ty.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32)?;
                    ty.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32)?;
                    ty.SetUINT32(&MF_MT_AVG_BITRATE, s.bitrate_kbps * 1000)?;
                    ty.SetUINT32(&MF_MT_VIDEO_PROFILE, profile)?;
                    t.SetOutputType(output, &ty, 0)
                })()
            };
            match result {
                Ok(()) => return Ok(profile),
                Err(e) => last_err = Some(e),
            }
        }
        Err(last_err
            .map(EncodeError::from)
            .unwrap_or(EncodeError::EncoderNotFound(s.codec)))
    }

    fn configure(
        t: IMFTransform,
        size: (u32, u32),
        s: Settings,
        device: Option<&ID3D11Device>,
        cancel: Arc<CancelSignal>,
    ) -> Result<Self> {
        let packed_input_size = nv12_buffer_size(size.0, size.1)?;
        // SAFETY: Configures the transform exclusively on the worker MTA.
        unsafe {
            let async_events = if let Ok(attrs) = t.GetAttributes() {
                let _ = attrs.SetUINT32(&MF_LOW_LATENCY, 1);
                if attrs.GetUINT32(&MF_TRANSFORM_ASYNC).unwrap_or(0) != 0 {
                    attrs.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)?;
                    Some(t.cast::<IMFMediaEventGenerator>()?)
                } else {
                    None
                }
            } else {
                None
            };
            let mut manager = None;
            let mut dxgi_context = None;
            let mut dxgi_pool = None;
            if let Some(dev) = device {
                let context = ensure_multithread_protected(dev)?;
                if t.GetAttributes()?.GetUINT32(&MF_SA_D3D11_AWARE)? == 0 {
                    return Err(EncodeError::Unsupported("MFT is not D3D11 aware"));
                }
                let mut token = 0;
                MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
                let mgr = manager.as_ref().ok_or(EncodeError::DeviceLost)?;
                mgr.ResetDevice(dev, token)?;
                t.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, mgr.as_raw() as usize)?;
                dxgi_context = Some((dev.clone(), context));
                dxgi_pool = Some(DxgiSurfacePool::new());
            }
            let api: ICodecAPI = t.cast()?;
            let _ = api.SetValue(&CODECAPI_AVLowLatencyMode, &VARIANT::from(true));
            let _ = api.SetValue(&CODECAPI_AVEncMPVDefaultBPictureCount, &VARIANT::from(0u32));
            let mut input = [0];
            let mut output = [0];
            let _ = t.GetStreamIDs(&mut input, &mut output);
            let selected_profile = Self::configure_output_type(&t, output[0], size, s)?;
            let ty = MFCreateMediaType()?;
            ty.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            ty.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
            ty.SetUINT64(&MF_MT_FRAME_SIZE, ((size.0 as u64) << 32) | size.1 as u64)?;
            ty.SetUINT64(&MF_MT_FRAME_RATE, ((s.fps as u64) << 32) | 1)?;
            ty.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, (1u64 << 32) | 1)?;
            ty.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
            ty.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32)?;
            ty.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32)?;
            ty.SetUINT32(&MF_MT_DEFAULT_STRIDE, size.0)?;
            t.SetInputType(input[0], &ty, 0)?;

            apply_rate_control(&api, s);
            let _ = api.SetValue(
                &CODECAPI_AVEncCommonQualityVsSpeed,
                &VARIANT::from(QUALITY_VS_SPEED_FAST),
            );
            let _ = api.SetValue(
                &CODECAPI_AVEncMPVGOPSize,
                &VARIANT::from(s.fps.saturating_mul(10).max(1)),
            );
            if s.codec == VideoCodec::H264 {
                let cabac = selected_profile != eAVEncH264VProfile_Base.0 as u32;
                let _ = api.SetValue(&CODECAPI_AVEncH264CABACEnable, &VARIANT::from(cabac));
            }

            let input_stride = match t
                .GetInputCurrentType(input[0])
                .and_then(|current| current.GetUINT32(&MF_MT_DEFAULT_STRIDE))
            {
                Ok(raw) => parse_default_stride(raw, size.0)?,
                Err(_) => size.0,
            };
            let input_size = nv12_buffer_size(input_stride, size.1)?;

            t.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            let events = match async_events {
                Some(generator) => Some(EventBridge::new(generator, cancel)?),
                None => None,
            };
            t.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            let frame_size = ((size.0 as u64) << 32) | size.1 as u64;
            let headers = Self::read_headers(&t, output[0], s.codec, frame_size)?;
            let mut input_info = MFT_INPUT_STREAM_INFO::default();
            t.GetInputStreamInfo(input[0], &mut input_info)?;
            let _ = alignment_mask(input_info.cbAlignment)?;
            Ok(Self {
                codec: s.codec,
                adapter: None,
                size: frame_size,
                packed_input_size,
                input_stride,
                input_size,
                input_info,
                in_flight: 0,
                ready_outputs: VecDeque::new(),
                reusable: None,
                transform: t,
                _manager: manager,
                dxgi_context,
                dxgi_pool,
                api,
                events,
                input: input[0],
                output: output[0],
                pts: 0,
                duration: 10_000_000 / i64::from(s.fps.max(1)),
                headers,
            })
        }
    }

    fn matches_output(ty: &IMFMediaType, codec: VideoCodec, size: u64) -> bool {
        let (subtype, profile) = output_format(codec);
        // SAFETY: Only reads attributes from a live media type in the worker MTA.
        unsafe {
            ty.GetGUID(&MF_MT_SUBTYPE).ok() == Some(subtype)
                && ty.GetUINT64(&MF_MT_FRAME_SIZE).ok() == Some(size)
                && (codec != VideoCodec::HEVC
                    || ty.GetUINT32(&MF_MT_VIDEO_PROFILE).unwrap_or(profile) == profile)
        }
    }

    fn read_headers(
        t: &IMFTransform,
        output: u32,
        codec: VideoCodec,
        size: u64,
    ) -> Result<Vec<u8>> {
        // SAFETY: The negotiated output type owns the blob for the duration of the copy.
        unsafe {
            let output_type = t.GetOutputCurrentType(output)?;
            if !Self::matches_output(&output_type, codec, size) {
                return Err(EncodeError::Unsupported("unexpected encoder output type"));
            }
            let size = output_type
                .GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER)
                .unwrap_or(0) as usize;
            if size > MAX_UNIT {
                return Err(EncodeError::Unsupported("oversized MFT sequence header"));
            }
            let mut headers = vec![0; size];
            if !headers.is_empty() {
                output_type.GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut headers, None)?;
            }
            Ok(headers)
        }
    }

    fn rate(&self, s: Settings) -> windows::core::Result<()> {
        let bps = s.bitrate_kbps * 1000;
        let vbv_bytes = vbv_buffer_bytes(s.bitrate_kbps, s.fps);
        // SAFETY: Called on the worker MTA with matching VT_UI4 VARIANT values.
        unsafe {
            self.api
                .SetValue(&CODECAPI_AVEncCommonMeanBitRate, &VARIANT::from(bps))?;
            let _ = self
                .api
                .SetValue(&CODECAPI_AVEncCommonMaxBitRate, &VARIANT::from(bps));
            let _ = self
                .api
                .SetValue(&CODECAPI_AVEncCommonBufferSize, &VARIANT::from(vbv_bytes));
            Ok(())
        }
    }

    fn negotiate_output_change(&mut self) -> Result<()> {
        // SAFETY: Queries and updates output media type on the worker MTA.
        unsafe {
            let ty = (0..32)
                .map_while(|i| self.transform.GetOutputAvailableType(self.output, i).ok())
                .find(|ty| Self::matches_output(ty, self.codec, self.size))
                .ok_or(EncodeError::Unsupported("unexpected encoder output type"))?;
            self.transform.SetOutputType(self.output, &ty, 0)?;
        }
        self.headers = Self::read_headers(&self.transform, self.output, self.codec, self.size)?;
        Ok(())
    }

    fn pull_output_sample(&mut self, bytes: &mut Vec<u8>) -> Result<(bool, bool, bool)> {
        let mut changed = false;
        // SAFETY: Calls ProcessOutput with caller-owned or provider-owned samples on the worker MTA.
        let (out, incomplete) = unsafe {
            loop {
                let info = self.transform.GetOutputStreamInfo(self.output)?;
                let out = if info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32 == 0 {
                    let s = MFCreateSample()?;
                    let b = MFCreateAlignedMemoryBuffer(
                        info.cbSize.max(self.input_size),
                        alignment_mask(info.cbAlignment)?,
                    )?;
                    s.AddBuffer(&b)?;
                    Some(s)
                } else {
                    None
                };
                let mut data = MFT_OUTPUT_DATA_BUFFER {
                    dwStreamID: self.output,
                    pSample: ManuallyDrop::new(out),
                    ..Default::default()
                };
                let r = self
                    .transform
                    .ProcessOutput(0, std::slice::from_mut(&mut data), &mut 0);
                let out = ManuallyDrop::into_inner(data.pSample);
                let status = data.dwStatus;
                drop(ManuallyDrop::into_inner(data.pEvents));
                if r.as_ref()
                    .is_err_and(|e| e.code() == MF_E_TRANSFORM_STREAM_CHANGE)
                    && !changed
                {
                    self.negotiate_output_change()?;
                    changed = true;
                    continue;
                }
                if r.as_ref()
                    .is_err_and(|e| e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT)
                {
                    return Ok((false, changed, false));
                }
                r?;
                let sample = out.ok_or(EncodeError::Unsupported("empty MFT output"))?;
                let incomplete = (status & MFT_OUTPUT_DATA_BUFFER_INCOMPLETE.0 as u32) != 0;
                break (sample, incomplete);
            }
        };
        // SAFETY: Extracts and safely locks a contiguous view of the produced bitstream.
        let b = unsafe { out.ConvertToContiguousBuffer()? };
        let (_guard, ptr, _max_len, len) = BufferLock::lock(&b)?;
        if len == 0 || len > MAX_UNIT {
            return Err(EncodeError::Unsupported("invalid MFT frame size"));
        }
        bytes.clear();
        // SAFETY: `BufferLock::lock` validated `!ptr.is_null()` and `len <= max_len`.
        bytes.extend_from_slice(unsafe { std::slice::from_raw_parts(ptr, len) });
        Ok((true, changed, incomplete))
    }

    fn pull_and_finish(&mut self, bytes: Vec<u8>, require_refresh: bool) -> Answer {
        finish_unit(self.codec, bytes, &self.headers, require_refresh)
    }

    fn submit_input(
        &mut self,
        refresh: bool,
        surface: Option<&ID3D11Texture2D>,
        fill: impl FnOnce(*mut u8, usize) -> Result<()>,
    ) -> Result<()> {
        // SAFETY: Constructs and submits a single input sample owned by the transform
        // until the transform either returns synchronously or retains its own copy.
        unsafe {
            if refresh {
                self.api
                    .SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &VARIANT::from(1u32))?;
            }
            let (sample, buffer) = if let Some(texture) = surface {
                if self.input_info.dwFlags & MFT_INPUT_STREAM_DOES_NOT_ADDREF.0 as u32 == 0 {
                    let (device, context) =
                        self.dxgi_context.as_ref().ok_or(EncodeError::DeviceLost)?;
                    let pool = self.dxgi_pool.as_ref().ok_or(EncodeError::DeviceLost)?;
                    pool.checkout_sample(device, context, texture, self.packed_input_size)?
                } else {
                    let buffer =
                        MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, texture, 0, false)?;
                    let max_len = buffer.GetMaxLength().unwrap_or(self.packed_input_size);
                    buffer.SetCurrentLength(self.packed_input_size.min(max_len))?;
                    let sample = MFCreateSample()?;
                    sample.AddBuffer(&buffer)?;
                    (sample, buffer)
                }
            } else {
                let (sample, buffer) = match self.reusable.take() {
                    Some(pair) => pair,
                    None => {
                        let sample = MFCreateSample()?;
                        let buffer = MFCreateAlignedMemoryBuffer(
                            self.input_size.max(self.input_info.cbSize),
                            alignment_mask(self.input_info.cbAlignment)?,
                        )?;
                        sample.AddBuffer(&buffer)?;
                        (sample, buffer)
                    }
                };
                {
                    let (_guard, ptr, max_len, _cur_len) = BufferLock::lock(&buffer)?;
                    if max_len < self.input_size as usize {
                        return Err(EncodeError::Unsupported("MFT input buffer too small"));
                    }
                    fill(ptr, max_len)?;
                }
                buffer.SetCurrentLength(self.input_size)?;
                (sample, buffer)
            };
            sample.SetSampleTime(self.pts)?;
            sample.SetSampleDuration(self.duration)?;
            self.pts += self.duration;
            self.transform.ProcessInput(self.input, &sample, 0)?;
            self.in_flight = self.in_flight.saturating_add(1);
            // Some asynchronous transforms keep the sample. Only reuse a slot
            // when the transform explicitly guarantees synchronous consumption.
            if surface.is_none()
                && self.input_info.dwFlags & MFT_INPUT_STREAM_DOES_NOT_ADDREF.0 as u32 != 0
            {
                self.reusable = Some((sample, buffer));
            }
            Ok(())
        }
    }

    fn drain_queued_for_refresh(&mut self) -> Option<(Vec<u8>, bool)> {
        let mut found = None;
        while let Some((unit, key)) = self.ready_outputs.pop_front() {
            if key && found.is_none() {
                found = Some((unit, true));
            }
        }
        found
    }

    fn frame(
        &mut self,
        refresh: bool,
        mut bytes: Vec<u8>,
        surface: Option<&ID3D11Texture2D>,
        fill: impl FnOnce(*mut u8, usize) -> Result<()>,
    ) -> Answer {
        if refresh {
            if let Some(keyframe) = self.drain_queued_for_refresh() {
                return Ok(keyframe);
            }
        } else if let Some(queued) = self.ready_outputs.pop_front() {
            return Ok(queued);
        }

        if self.events.is_some() {
            self.frame_async(refresh, bytes, surface, fill)
        } else {
            self.submit_input(refresh, surface, fill)?;
            self.pull_sync_output(refresh, &mut bytes)
        }
    }

    fn frame_async(
        &mut self,
        refresh: bool,
        mut bytes: Vec<u8>,
        surface: Option<&ID3D11Texture2D>,
        fill: impl FnOnce(*mut u8, usize) -> Result<()>,
    ) -> Answer {
        let mut stale_skipped = 0usize;
        let deadline = Instant::now() + EVENT_WAIT_TIMEOUT;
        loop {
            let wait = self
                .events
                .as_mut()
                .ok_or(EncodeError::WorkerStopped)?
                .wait_until(deadline, EventTracker::select_input_wait)?;
            match wait {
                InputWait::NeedInput => break,
                InputWait::HaveOutput => {
                    match drain_available_outputs(self, refresh, refresh, bytes)? {
                        DrainResult::Unit(unit, key) => return Ok((unit, key)),
                        DrainResult::NeedMoreInput(buf) => bytes = buf,
                        DrainResult::Stale(buf) => {
                            bytes = buf;
                            stale_skipped += 1;
                            if stale_skipped >= MAX_STALE_REFRESH_OUTPUTS {
                                return Err(EncodeError::Unsupported("MFT missing Annex B IDR"));
                            }
                        }
                    }
                }
            }
        }

        self.submit_input(refresh, surface, fill)?;
        let mut stale_after_submit = 0usize;
        loop {
            let deadline = Instant::now() + EVENT_WAIT_TIMEOUT;
            let wait = self
                .events
                .as_mut()
                .ok_or(EncodeError::WorkerStopped)?
                .wait_until(deadline, EventTracker::select_output_wait)?;
            match wait {
                OutputWait::NeedMoreInput => return Err(EncodeError::Busy),
                OutputWait::HaveOutput => {
                    match drain_available_outputs(self, refresh, false, bytes)? {
                        DrainResult::Unit(unit, key) => return Ok((unit, key)),
                        DrainResult::NeedMoreInput(_) => return Err(EncodeError::Busy),
                        DrainResult::Stale(buf) => {
                            bytes = buf;
                            stale_after_submit += 1;
                            if stale_after_submit >= MAX_STALE_REFRESH_OUTPUTS {
                                return Err(EncodeError::Unsupported("MFT missing Annex B IDR"));
                            }
                        }
                    }
                }
            }
        }
    }

    fn pull_sync_output(&mut self, refresh: bool, bytes: &mut Vec<u8>) -> Answer {
        let mut buf = std::mem::take(bytes);
        let mut stale_skipped = 0usize;
        loop {
            match drain_available_outputs(self, refresh, false, buf)? {
                DrainResult::Unit(unit, key) => return Ok((unit, key)),
                DrainResult::NeedMoreInput(returned) => {
                    *bytes = returned;
                    return Err(EncodeError::Busy);
                }
                DrainResult::Stale(returned) => {
                    buf = returned;
                    stale_skipped += 1;
                    if stale_skipped >= MAX_STALE_REFRESH_OUTPUTS {
                        *bytes = buf;
                        return Err(EncodeError::Unsupported("MFT missing Annex B IDR"));
                    }
                }
            }
        }
    }
}

enum DrainResult {
    Unit(Vec<u8>, bool),
    Stale(Vec<u8>),
    NeedMoreInput(Vec<u8>),
}

trait OutputDrain {
    fn pull_sample(&mut self, bytes: &mut Vec<u8>) -> Result<(bool, bool, bool)>;
    fn finish_sample(&mut self, bytes: Vec<u8>, require_refresh: bool) -> Answer;
    fn state_mut(&mut self) -> (&mut usize, &mut VecDeque<(Vec<u8>, bool)>);
}

impl OutputDrain for Transform {
    fn pull_sample(&mut self, bytes: &mut Vec<u8>) -> Result<(bool, bool, bool)> {
        self.pull_output_sample(bytes)
    }

    fn finish_sample(&mut self, bytes: Vec<u8>, require_refresh: bool) -> Answer {
        self.pull_and_finish(bytes, require_refresh)
    }

    fn state_mut(&mut self) -> (&mut usize, &mut VecDeque<(Vec<u8>, bool)>) {
        (&mut self.in_flight, &mut self.ready_outputs)
    }
}

fn drain_available_outputs<D: OutputDrain>(
    source: &mut D,
    refresh: bool,
    allow_stale: bool,
    mut bytes: Vec<u8>,
) -> Result<DrainResult> {
    let mut selected: Option<(Vec<u8>, bool)> = None;
    let mut skipped_stale = false;
    for _ in 0..MAX_SYNC_OUTPUT_PULLS {
        let (produced, changed, incomplete) = source.pull_sample(&mut bytes)?;
        if !produced {
            return match selected {
                Some((unit, key)) => Ok(DrainResult::Unit(unit, key)),
                None if skipped_stale => Ok(DrainResult::Stale(bytes)),
                None => Ok(DrainResult::NeedMoreInput(bytes)),
            };
        }
        let remaining_in_flight = {
            let (in_flight, _) = source.state_mut();
            if !incomplete {
                *in_flight = in_flight.saturating_sub(1);
            }
            *in_flight
        };
        let taken = std::mem::take(&mut bytes);
        if refresh && (allow_stale || remaining_in_flight > 0) && !changed {
            let (unit, key) = source.finish_sample(taken, false)?;
            if key && selected.is_none() {
                selected = Some((unit, true));
            } else {
                skipped_stale = true;
                bytes = unit;
                bytes.clear();
            }
            if !incomplete {
                break;
            }
            continue;
        }
        let require_refresh = (refresh && selected.is_none()) || changed;
        let unit = source.finish_sample(taken, require_refresh)?;
        if selected.is_none() {
            selected = Some(unit);
        } else {
            let (_, ready_outputs) = source.state_mut();
            if ready_outputs.len() < MAX_READY_OUTPUTS {
                ready_outputs.push_back(unit);
            }
        }
        if !incomplete {
            break;
        }
    }
    Ok(match selected {
        Some((unit, key)) => DrainResult::Unit(unit, key),
        None => DrainResult::Stale(bytes),
    })
}

impl Drop for Transform {
    fn drop(&mut self) {
        // Close the event bridge before shutting down the transform so any
        // shutdown callback exits immediately without retaining async results.
        drop(self.events.take());
        // SAFETY: The worker MTA owns the transform and flushes/shuts it down once.
        unsafe {
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
        }
        shutdown_transform(&self.transform);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_change_must_preserve_hevc_main_and_dimensions() {
        let _mf = Runtime::new().unwrap();
        let size = (1920u64 << 32) | 1080;
        // SAFETY: The empty test media type and its attributes live inside the MF runtime.
        unsafe {
            let ty = MFCreateMediaType().unwrap();
            ty.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_HEVC).unwrap();
            ty.SetUINT64(&MF_MT_FRAME_SIZE, size).unwrap();
            ty.SetUINT32(&MF_MT_VIDEO_PROFILE, eAVEncH265VProfile_Main_420_8.0 as u32)
                .unwrap();
            assert!(Transform::matches_output(&ty, VideoCodec::HEVC, size));
            assert!(!Transform::matches_output(&ty, VideoCodec::HEVC, size + 2));
            assert!(!Transform::matches_output(&ty, VideoCodec::H264, size));
            ty.SetUINT32(
                &MF_MT_VIDEO_PROFILE,
                eAVEncH265VProfile_Main_420_10.0 as u32,
            )
            .unwrap();
            assert!(!Transform::matches_output(&ty, VideoCodec::HEVC, size));
        }
    }

    #[test]
    fn worker_timeout_closes_requests_and_cancels_signal() {
        let (tx, requests) = mpsc::sync_channel(1);
        let (_answers, rx) = mpsc::channel();
        let (_done_tx, done) = mpsc::sync_channel(1);
        let cancel = Arc::new(CancelSignal::new());
        let mut handle = Handle {
            drained: false,
            adapter: Arc::default(),
            cancel: Arc::clone(&cancel),
            done,
            tx: Some(tx),
            rx,
            worker: None,
            settings: Settings {
                codec: VideoCodec::H264,
                fps: 60,
                bitrate_kbps: 10_000,
            },
        };
        assert!(matches!(
            handle.receive(Duration::ZERO),
            Err(EncodeError::Timeout(_))
        ));
        assert!(cancel.is_cancelled());
        assert!(matches!(
            requests.try_recv(),
            Err(mpsc::TryRecvError::Disconnected)
        ));
        assert!(matches!(
            handle.reconfigure(handle.settings),
            Err(EncodeError::WorkerStopped)
        ));
    }

    #[test]
    fn rejects_incompatible_surfaces_and_invalid_rates() {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: 640,
            Height: 360,
            Format: DXGI_FORMAT_NV12,
            ArraySize: 1,
            MipLevels: 1,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            ..Default::default()
        };
        let size = (640, 360);
        assert!(matches_nv12(&desc, size));
        for other in [
            D3D11_TEXTURE2D_DESC {
                ArraySize: 2,
                ..desc
            },
            D3D11_TEXTURE2D_DESC {
                MipLevels: 2,
                ..desc
            },
            D3D11_TEXTURE2D_DESC {
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 2,
                    Quality: 0,
                },
                ..desc
            },
        ] {
            assert!(!matches_nv12(&other, size));
        }
        let s = Settings {
            codec: VideoCodec::H264,
            bitrate_kbps: 650,
            fps: 30,
        };
        assert!(validate_settings(s).is_ok());
        assert!(validate_settings(Settings { fps: 0, ..s }).is_err());
        assert!(validate_settings(Settings {
            bitrate_kbps: u32::MAX,
            ..s
        })
        .is_err());
    }

    #[test]
    fn event_tracker_preserves_output_and_handles_buffering_and_drain() {
        let mut tracker = EventTracker::default();
        tracker.record(TransformEvent::HaveOutput);
        tracker.record(TransformEvent::HaveOutput);
        assert_eq!(tracker.select_input_wait(), Some(InputWait::HaveOutput));
        assert_eq!(tracker.pending_outputs, 1);
        tracker.record(TransformEvent::NeedInput);
        assert_eq!(tracker.select_input_wait(), Some(InputWait::NeedInput));
        assert_eq!(tracker.pending_outputs, 1);
        assert_eq!(tracker.select_output_wait(), Some(OutputWait::HaveOutput));
        assert_eq!(tracker.select_output_wait(), None);

        // A NeedInput arriving while waiting for output signals buffering
        // without consuming the input credit needed for the next frame.
        tracker.record(TransformEvent::NeedInput);
        assert_eq!(
            tracker.select_output_wait(),
            Some(OutputWait::NeedMoreInput)
        );
        assert_eq!(tracker.credits, 1);
        assert_eq!(tracker.select_input_wait(), Some(InputWait::NeedInput));
        assert_eq!(tracker.credits, 0);

        tracker.record(TransformEvent::DrainComplete);
        assert!(tracker.take_drain_complete());
        assert!(!tracker.take_drain_complete());
    }

    #[test]
    fn event_bridge_delivers_events_and_cancels_immediately_without_events() {
        let _mf = Runtime::new().unwrap();
        // SAFETY: Creates and shuts down a real MF event queue inside the test MTA.
        let queue = unsafe { MFCreateEventQueue().unwrap() };
        let cancel = Arc::new(CancelSignal::new());
        let mut bridge = EventBridge::new(queue.clone(), Arc::clone(&cancel)).unwrap();

        unsafe {
            queue
                .QueueEventParamVar(
                    METransformHaveOutput.0 as u32,
                    &GUID::zeroed(),
                    S_OK,
                    std::ptr::null(),
                )
                .unwrap();
            queue
                .QueueEventParamVar(
                    METransformNeedInput.0 as u32,
                    &GUID::zeroed(),
                    S_OK,
                    std::ptr::null(),
                )
                .unwrap();
            queue
                .QueueEventParamVar(
                    METransformDrainComplete.0 as u32,
                    &GUID::zeroed(),
                    S_OK,
                    std::ptr::null(),
                )
                .unwrap();
        }
        let deadline = Instant::now() + Duration::from_millis(500);
        let mut saw_need_input = false;
        let mut saw_have_output = false;
        while !(saw_need_input && saw_have_output) {
            match bridge
                .wait_until(deadline, EventTracker::select_input_wait)
                .unwrap()
            {
                InputWait::NeedInput => saw_need_input = true,
                InputWait::HaveOutput => saw_have_output = true,
            }
        }
        assert!(saw_need_input && saw_have_output);
        let drained = bridge
            .wait_until(deadline, |t| t.take_drain_complete().then_some(()))
            .is_ok();
        assert!(drained);

        let trigger = Arc::clone(&cancel);
        let triggered_at = Arc::new(Mutex::new(None));
        let recorded = Arc::clone(&triggered_at);
        let canceller = thread::spawn(move || {
            thread::sleep(Duration::from_millis(15));
            *recorded.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
            trigger.trigger();
        });
        let started = Instant::now();
        let err = bridge.wait_until(Instant::now() + Duration::from_secs(2), |t| {
            t.select_input_wait()
        });
        let finished = Instant::now();
        canceller.join().unwrap();
        assert!(matches!(err, Err(EncodeError::WorkerStopped)));
        let fired = triggered_at
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .expect("canceller recorded trigger time");
        let wake_latency = finished.saturating_duration_since(fired);
        assert!(
            wake_latency < Duration::from_millis(250)
                && finished.saturating_duration_since(started) < Duration::from_secs(2),
            "cancellation wake waited {wake_latency:?}"
        );

        drop(bridge);
        unsafe {
            let _ = queue.Shutdown();
        }
    }

    #[test]
    fn event_bridge_handles_queue_shutdown_cleanly() {
        let _mf = Runtime::new().unwrap();
        // SAFETY: Creates and shuts down isolated MF event queues inside the test MTA.
        let already_closed = unsafe { MFCreateEventQueue().unwrap() };
        unsafe {
            already_closed.Shutdown().unwrap();
        }
        assert!(matches!(
            EventBridge::new(already_closed, Arc::new(CancelSignal::new())),
            Err(EncodeError::WorkerStopped)
        ));

        let queue = unsafe { MFCreateEventQueue().unwrap() };
        let cancel = Arc::new(CancelSignal::new());
        let mut bridge = EventBridge::new(queue.clone(), cancel).unwrap();
        unsafe {
            queue.Shutdown().unwrap();
        }
        // IMFMediaEventQueue::Shutdown may discard a pending callback rather than
        // invoking it, so waiting must return cleanly with stop or timeout instead
        // of hanging or panicking, and dropping the bridge must release resources.
        let err = bridge.wait_until(Instant::now() + Duration::from_millis(100), |t| {
            t.select_input_wait()
        });
        assert!(matches!(
            err,
            Err(EncodeError::WorkerStopped | EncodeError::Timeout(_) | EncodeError::Windows(_))
        ));
    }

    #[test]
    fn handle_drop_wakes_idle_event_bridge_and_releases_worker_slot() {
        let pool = Arc::new(AtomicUsize::new(0));
        let worker_pool = Arc::clone(&pool);
        assert!(try_acquire_worker(&pool, MAX_WORKERS));
        let (tx, _requests) = mpsc::sync_channel(1);
        let (_answers, rx) = mpsc::channel();
        let (done_tx, done) = mpsc::sync_channel(1);
        let cancel = Arc::new(CancelSignal::new());
        let worker_cancel = Arc::clone(&cancel);
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        let worker = thread::spawn(move || {
            let _mf = Runtime::new().unwrap();
            // SAFETY: Creates an isolated MF event queue owned by this test thread.
            let queue = unsafe { MFCreateEventQueue().unwrap() };
            let mut bridge = EventBridge::new(queue.clone(), worker_cancel).unwrap();
            let _ = ready_tx.send(());
            let _ = bridge.wait_until(Instant::now() + Duration::from_secs(2), |t| {
                t.select_input_wait()
            });
            drop(bridge);
            unsafe {
                let _ = queue.Shutdown();
            }
            worker_pool.fetch_sub(1, Ordering::Relaxed);
            let _ = done_tx.send(());
        });
        ready_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        thread::sleep(Duration::from_millis(10));
        let started = Instant::now();
        drop(Handle {
            drained: false,
            adapter: Arc::default(),
            cancel,
            done,
            tx: Some(tx),
            rx,
            worker: Some(worker),
            settings: Settings {
                codec: VideoCodec::H264,
                fps: 60,
                bitrate_kbps: 10_000,
            },
        });
        assert!(started.elapsed() < Duration::from_millis(250));
        assert_eq!(pool.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn alignment_mask_and_stride_helpers_validate_bounds() {
        assert_eq!(alignment_mask(0).unwrap(), 0);
        assert_eq!(alignment_mask(1).unwrap(), 0);
        assert_eq!(alignment_mask(2).unwrap(), 1);
        assert_eq!(alignment_mask(4).unwrap(), 3);
        assert_eq!(alignment_mask(16).unwrap(), 15);
        assert_eq!(alignment_mask(12).unwrap(), 15);
        assert_eq!(alignment_mask(4096).unwrap(), 4095);
        assert_eq!(alignment_mask(8192).unwrap(), 8191);
        assert!(alignment_mask(u32::MAX).is_err());

        assert_eq!(parse_default_stride(1366, 1366).unwrap(), 1366);
        assert_eq!(parse_default_stride(1376, 1366).unwrap(), 1376);
        assert!(parse_default_stride(1360, 1366).is_err());
        assert!(parse_default_stride((-1376i32) as u32, 1366).is_err());

        assert_eq!(nv12_buffer_size(1376, 768).unwrap(), 1376 * 1152);
        assert!(nv12_buffer_size(u32::MAX, 4).is_err());
    }

    #[test]
    fn nv12_copy_respects_source_pitch_and_destination_stride() {
        let width = 10usize;
        let height = 4u32;
        let rows = nv12_rows(height).unwrap();
        let src_pitch = 16usize;
        let dst_stride = 12usize;
        let mut src = vec![0xAAu8; src_pitch * rows];
        for r in 0..rows {
            for c in 0..width {
                src[r * src_pitch + c] = (r * 16 + c) as u8;
            }
        }
        let mut dst = vec![0xFFu8; dst_stride * rows];
        // SAFETY: Both vectors are allocated for their full strided byte counts and disjoint.
        unsafe {
            copy_nv12_planes(
                src.as_ptr(),
                src_pitch,
                dst.as_mut_ptr(),
                dst_stride,
                width,
                height,
                dst.len(),
            )
            .unwrap();
        }
        for r in 0..rows {
            let row = &dst[r * dst_stride..(r + 1) * dst_stride];
            for (c, &byte) in row[..width].iter().enumerate() {
                assert_eq!(byte, (r * 16 + c) as u8);
            }
            assert_eq!(&row[width..], &[0, 0]);
        }
        // SAFETY: Validation fails before any pointer dereference.
        unsafe {
            assert!(copy_nv12_planes(
                src.as_ptr(),
                width - 1,
                dst.as_mut_ptr(),
                dst_stride,
                width,
                height,
                dst.len(),
            )
            .is_err());
            assert!(copy_nv12_planes(
                src.as_ptr(),
                src_pitch,
                dst.as_mut_ptr(),
                dst_stride,
                width,
                height,
                dst.len() - 1,
            )
            .is_err());
        }
    }

    #[test]
    fn buffer_lock_works_with_zero_and_sixteen_alignment_and_unlocks_on_drop() {
        let _mf = Runtime::new().unwrap();
        for alignment in [0u32, 1, 16] {
            // SAFETY: Allocates and locks an MF memory buffer inside the test MTA.
            let buffer = unsafe {
                MFCreateAlignedMemoryBuffer(64, alignment_mask(alignment).unwrap()).unwrap()
            };
            {
                let (_guard, ptr, max_len, cur_len) = BufferLock::lock(&buffer).unwrap();
                assert!(!ptr.is_null());
                assert!(max_len >= 64);
                assert_eq!(cur_len, 0);
                // SAFETY: `BufferLock` holds `buffer` locked for `max_len >= 64` bytes.
                unsafe {
                    ptr.write_bytes(0x42, 32);
                }
            }
            // SAFETY: `buffer` is unlocked after dropping `_guard` and holds 64 bytes.
            unsafe {
                buffer.SetCurrentLength(32).unwrap();
            }
            let (_guard, ptr, max_len, cur_len) = BufferLock::lock(&buffer).unwrap();
            assert!(max_len >= 64);
            assert_eq!(cur_len, 32);
            // SAFETY: `BufferLock` validated `!ptr.is_null()` and `cur_len <= max_len`.
            let slice = unsafe { std::slice::from_raw_parts(ptr, cur_len) };
            assert!(slice.iter().all(|&b| b == 0x42));
        }
    }

    #[test]
    fn drain_available_outputs_queues_incomplete_fragments_and_skips_stale_refresh() {
        struct MockDrain {
            steps: VecDeque<(Vec<u8>, bool, bool, bool)>,
            in_flight: usize,
            ready_outputs: VecDeque<(Vec<u8>, bool)>,
        }
        impl OutputDrain for MockDrain {
            fn pull_sample(&mut self, bytes: &mut Vec<u8>) -> Result<(bool, bool, bool)> {
                let Some((data, produced, changed, incomplete)) = self.steps.pop_front() else {
                    return Ok((false, false, false));
                };
                bytes.clear();
                bytes.extend_from_slice(&data);
                Ok((produced, changed, incomplete))
            }
            fn finish_sample(&mut self, bytes: Vec<u8>, require_refresh: bool) -> Answer {
                let key = bytes.first() == Some(&1);
                if require_refresh && !key {
                    return Err(EncodeError::Unsupported("missing IDR"));
                }
                Ok((bytes, key))
            }
            fn state_mut(&mut self) -> (&mut usize, &mut VecDeque<(Vec<u8>, bool)>) {
                (&mut self.in_flight, &mut self.ready_outputs)
            }
        }

        let mut non_refresh = MockDrain {
            steps: VecDeque::from([
                (vec![0, 10], true, false, true),
                (vec![0, 20], true, false, false),
            ]),
            in_flight: 1,
            ready_outputs: VecDeque::new(),
        };
        match drain_available_outputs(&mut non_refresh, false, false, Vec::new()).unwrap() {
            DrainResult::Unit(unit, key) => {
                assert_eq!(unit, vec![0, 10]);
                assert!(!key);
            }
            _ => panic!("expected first fragment"),
        }
        assert_eq!(non_refresh.in_flight, 0);
        assert_eq!(
            non_refresh.ready_outputs.pop_front(),
            Some((vec![0, 20], false))
        );

        let mut refresh_incomplete = MockDrain {
            steps: VecDeque::from([
                (vec![0, 1], true, false, true),
                (vec![1, 2], true, false, false),
            ]),
            in_flight: 1,
            ready_outputs: VecDeque::new(),
        };
        match drain_available_outputs(&mut refresh_incomplete, true, false, Vec::new()).unwrap() {
            DrainResult::Unit(unit, key) => {
                assert_eq!(unit, vec![1, 2]);
                assert!(key);
            }
            _ => panic!("expected keyframe fragment"),
        }
        assert_eq!(refresh_incomplete.in_flight, 0);

        let mut pre_submit_stale = MockDrain {
            steps: VecDeque::from([
                (vec![0, 1], true, false, true),
                (vec![0, 2], true, false, false),
            ]),
            in_flight: 1,
            ready_outputs: VecDeque::new(),
        };
        assert!(matches!(
            drain_available_outputs(&mut pre_submit_stale, true, true, Vec::new()).unwrap(),
            DrainResult::Stale(_)
        ));
        assert_eq!(pre_submit_stale.in_flight, 0);
    }

    #[test]
    fn encode_restores_scratch_capacity_when_worker_queue_is_full() {
        let (tx, _requests) = mpsc::sync_channel(1);
        let (_answers, rx) = mpsc::channel();
        let (_done_tx, done) = mpsc::sync_channel(1);
        let settings = Settings {
            codec: VideoCodec::H264,
            fps: 60,
            bitrate_kbps: 10_000,
        };
        let mut handle = Handle {
            drained: false,
            adapter: Arc::default(),
            cancel: Arc::new(CancelSignal::new()),
            done,
            tx: Some(tx),
            rx,
            worker: None,
            settings,
        };
        // Fill the single-slot request queue via a direct D3D11-less check using
        // a real device created only if hardware/WARP is available.
        let mut device = None;
        // SAFETY: Creates a minimal WARP D3D11 device solely to hold a typed texture handle.
        let hr = unsafe {
            D3D11CreateDevice(
                None,
                windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_WARP,
                None,
                D3D11_CREATE_DEVICE_FLAG(0),
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                None,
            )
        };
        if hr.is_ok() {
            let device = device.unwrap();
            let desc = D3D11_TEXTURE2D_DESC {
                Width: 64,
                Height: 64,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_NV12,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_DEFAULT,
                ..Default::default()
            };
            let mut texture = None;
            // SAFETY: Valid NV12 texture descriptor on the isolated WARP device.
            unsafe {
                device
                    .CreateTexture2D(&desc, None, Some(&mut texture))
                    .unwrap();
            }
            let texture = texture.unwrap();
            handle
                .tx
                .as_ref()
                .unwrap()
                .try_send(Request {
                    scratch: Vec::new(),
                    input: texture.clone(),
                    settings,
                    refresh: false,
                })
                .unwrap();
            let mut scratch = Vec::with_capacity(4096);
            assert!(matches!(
                handle.encode(&texture, false, false, &mut scratch),
                Err(EncodeError::Busy)
            ));
            assert!(scratch.capacity() >= 4096);
        }
    }

    #[test]
    fn vbv_and_reopen_policy_preserve_floor_and_allow_bitrate_drops() {
        assert_eq!(vbv_buffer_bytes(200, 60), MIN_VBV_BYTES as u32);
        assert_eq!(vbv_buffer_bytes(10_000, 60), 41_666);
        assert_eq!(vbv_buffer_bytes(20_000, 60), 83_333);
        let now = Instant::now();
        let cooldown = Some(now + Duration::from_secs(2));
        assert!(!should_reopen_after_rate_error(
            10_000, 12_000, cooldown, now
        ));
        assert!(should_reopen_after_rate_error(10_000, 7_500, cooldown, now));
        assert!(should_reopen_after_rate_error(
            10_000,
            12_000,
            Some(now),
            now
        ));
    }

    #[test]
    fn worker_permit_pool_enforces_bound_and_releases() {
        let pool = AtomicUsize::new(0);
        for _ in 0..MAX_WORKERS {
            assert!(try_acquire_worker(&pool, MAX_WORKERS));
        }
        assert!(!try_acquire_worker(&pool, MAX_WORKERS));
        assert_eq!(pool.load(Ordering::Relaxed), MAX_WORKERS);
        for _ in 0..MAX_WORKERS {
            pool.fetch_sub(1, Ordering::Relaxed);
        }
        for _ in 0..10 {
            assert!(try_acquire_worker(&pool, MAX_WORKERS));
            pool.fetch_sub(1, Ordering::Relaxed);
        }
        assert_eq!(pool.load(Ordering::Relaxed), 0);
    }

    fn create_warp_device(protected: bool) -> Option<(ID3D11Device, ID3D11DeviceContext)> {
        let mut device = None;
        let mut context = None;
        // SAFETY: Creates an isolated WARP D3D11 device for unit testing.
        let hr = unsafe {
            D3D11CreateDevice(
                None,
                windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_WARP,
                None,
                D3D11_CREATE_DEVICE_FLAG(0),
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
        };
        if hr.is_err() {
            return None;
        }
        let device = device?;
        let context = context?;
        if protected {
            // SAFETY: Enables multithread protection on the test device context.
            unsafe {
                let _ = context
                    .cast::<ID3D11Multithread>()
                    .unwrap()
                    .SetMultithreadProtected(true);
            }
        }
        Some((device, context))
    }

    fn create_nv12_texture(
        device: &ID3D11Device,
        width: u32,
        height: u32,
        fill: Option<u8>,
    ) -> ID3D11Texture2D {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_NV12,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            ..Default::default()
        };
        let rows = nv12_rows(height).unwrap();
        let data = fill.map(|v| vec![v; width as usize * rows]);
        let init = data.as_ref().map(|bytes| D3D11_SUBRESOURCE_DATA {
            pSysMem: bytes.as_ptr().cast(),
            SysMemPitch: width,
            ..Default::default()
        });
        let mut texture = None;
        // SAFETY: Valid NV12 descriptor and optional initialized tightly packed plane buffer.
        unsafe {
            device
                .CreateTexture2D(
                    &desc,
                    init.as_ref().map(|s| s as *const _),
                    Some(&mut texture),
                )
                .unwrap();
        }
        texture.unwrap()
    }

    #[test]
    fn dxgi_factory_rejects_unprotected_d3d11_context() {
        let Some((device, context)) = create_warp_device(false) else {
            return;
        };
        let settings = Settings {
            codec: VideoCodec::H264,
            fps: 60,
            bitrate_kbps: 10_000,
        };
        assert!(matches!(
            Factory::Dxgi.open(&device, (320, 240), InputFormat::Nv12, settings),
            Err(EncodeError::Unsupported(_))
        ));
        assert!(matches!(
            ensure_multithread_protected(&device),
            Err(EncodeError::Unsupported(_))
        ));
        // SAFETY: Enables multithread protection on the isolated test device context.
        unsafe {
            let _ = context
                .cast::<ID3D11Multithread>()
                .unwrap()
                .SetMultithreadProtected(true);
        }
        assert!(ensure_multithread_protected(&device).is_ok());
    }

    #[test]
    fn staging_map_retries_blocking_only_on_was_still_drawing() {
        let mut flags = Vec::new();
        let (val, waited) = map_read_with_fallback(|flag| {
            flags.push(flag);
            Ok(42usize)
        })
        .unwrap();
        assert_eq!((val, waited), (42, false));
        assert_eq!(flags, vec![D3D11_MAP_FLAG_DO_NOT_WAIT.0 as u32]);

        let mut flags = Vec::new();
        let (val, waited) = map_read_with_fallback(|flag| {
            flags.push(flag);
            if flag != 0 {
                Err(windows::core::Error::from(DXGI_ERROR_WAS_STILL_DRAWING))
            } else {
                Ok(99usize)
            }
        })
        .unwrap();
        assert_eq!((val, waited), (99, true));
        assert_eq!(flags, vec![D3D11_MAP_FLAG_DO_NOT_WAIT.0 as u32, 0]);

        let mut flags = Vec::new();
        let err = map_read_with_fallback::<usize>(|flag| {
            flags.push(flag);
            Err(windows::core::Error::from(
                windows::Win32::Graphics::Dxgi::DXGI_ERROR_DEVICE_REMOVED,
            ))
        })
        .unwrap_err();
        assert!(matches!(err, EncodeError::Windows(_)));
        assert_eq!(flags, vec![D3D11_MAP_FLAG_DO_NOT_WAIT.0 as u32]);

        let err = map_read_with_fallback::<usize>(|_| {
            Err(windows::core::Error::from(DXGI_ERROR_WAS_STILL_DRAWING))
        })
        .unwrap_err();
        assert!(matches!(err, EncodeError::Windows(_)));
    }

    #[test]
    fn staging_ring_alternates_two_slots_and_reads_back_on_warp() {
        let Some((device, context)) = create_warp_device(true) else {
            return;
        };
        let tex_a = create_nv12_texture(&device, 64, 64, Some(0x22));
        let tex_b = create_nv12_texture(&device, 64, 64, Some(0x77));
        let mut ring = StagingRing::new(&device, (64, 64)).unwrap();
        assert_ne!(ring.slots[0].as_raw(), ring.slots[1].as_raw());
        let mut seen_indices = Vec::new();
        let mut seen_bytes = Vec::new();
        for (i, tex) in [&tex_a, &tex_b, &tex_a, &tex_b].into_iter().enumerate() {
            let (mapped, idx) = ring.copy_and_map(&context, tex).unwrap();
            seen_indices.push(idx);
            assert!(mapped.map.RowPitch >= 64);
            assert!(!mapped.map.pData.is_null());
            // SAFETY: Reads the first byte of the mapped Y plane before unmapping.
            let first = unsafe { *mapped.map.pData.cast::<u8>() };
            seen_bytes.push(first);
            drop(mapped);
            assert_eq!(idx, i % STAGING_RING_LEN);
        }
        assert_eq!(seen_indices, vec![0, 1, 0, 1]);
        assert_eq!(seen_bytes, vec![0x22, 0x77, 0x22, 0x77]);
    }

    #[test]
    fn dxgi_surface_pool_reuses_released_textures_and_never_reuses_retained() {
        let _mf = Runtime::new().unwrap();
        let Some((device, context)) = create_warp_device(true) else {
            return;
        };
        let source = create_nv12_texture(&device, 64, 64, Some(0x44));
        let packed_size = nv12_buffer_size(64, 64).unwrap();
        let pool = DxgiSurfacePool::new();

        let wait_idle = |target: usize| {
            let deadline = Instant::now() + Duration::from_secs(2);
            while pool.inner.in_flight.load(Ordering::Acquire) > target && Instant::now() < deadline
            {
                thread::yield_now();
            }
            assert_eq!(pool.inner.in_flight.load(Ordering::Acquire), target);
        };

        let get_texture = |buffer: &IMFMediaBuffer| -> ID3D11Texture2D {
            let dxgi: IMFDXGIBuffer = buffer.cast().unwrap();
            let mut raw = std::ptr::null_mut();
            // SAFETY: Retrieves an owned ID3D11Texture2D reference from the live DXGI buffer.
            unsafe {
                dxgi.GetResource(&ID3D11Texture2D::IID, &mut raw).unwrap();
                assert!(!raw.is_null());
                ID3D11Texture2D::from_raw(raw)
            }
        };

        let raw_of = |buffer: &IMFMediaBuffer| -> *mut c_void { get_texture(buffer).as_raw() };

        // Release returns the exact texture to the pool for reuse.
        let (sample, buffer) = pool
            .checkout_sample(&device, &context, &source, packed_size)
            .unwrap();
        let first_raw = raw_of(&buffer);
        assert_eq!(pool.inner.in_flight.load(Ordering::Acquire), 1);
        drop(buffer);
        drop(sample);
        wait_idle(0);
        assert_eq!(pool.inner.lock().free.len(), 1);

        let (sample2, buffer2) = pool
            .checkout_sample(&device, &context, &source, packed_size)
            .unwrap();
        let second_raw = raw_of(&buffer2);
        assert_eq!(second_raw, first_raw);
        // Simulate an MFT retaining the underlying texture after dropping the sample.
        let retained = get_texture(&buffer2);
        drop(buffer2);
        drop(sample2);
        wait_idle(0);
        assert_eq!(pool.inner.lock().free.len(), 0);

        let (sample3, buffer3) = pool
            .checkout_sample(&device, &context, &source, packed_size)
            .unwrap();
        assert_ne!(raw_of(&buffer3), first_raw);
        drop(buffer3);
        drop(sample3);
        drop(retained);
        wait_idle(0);

        // Enforce the live bound and free-list capacity.
        let mut live = Vec::with_capacity(DXGI_POOL_MAX_LIVE);
        for _ in 0..DXGI_POOL_MAX_LIVE {
            live.push(
                pool.checkout_sample(&device, &context, &source, packed_size)
                    .unwrap(),
            );
        }
        assert!(matches!(
            pool.checkout_sample(&device, &context, &source, packed_size),
            Err(EncodeError::Busy)
        ));
        drop(live);
        wait_idle(0);
        assert!(pool.inner.lock().free.len() <= DXGI_POOL_CAPACITY);
    }

    #[test]
    #[ignore = "requires Windows Media Foundation H.264 encoder"]
    fn software_refresh() {
        check_refresh(false);
    }
    #[test]
    #[ignore = "requires a hardware H.264 MFT with low latency support"]
    fn hardware_refresh() {
        check_refresh(true);
    }
    fn check_refresh(hardware: bool) {
        thread::spawn(move || {
            let _mf = Runtime::new().unwrap();
            let cancel = Arc::new(CancelSignal::new());
            let s = Settings {
                codec: VideoCodec::H264,
                fps: 30,
                bitrate_kbps: 1500,
            };
            let mut codec = Transform::open(hardware, (1280, 720), s, None, None, &cancel).unwrap();
            for refresh in [true, false, true] {
                let (data, key) = codec
                    .frame(refresh, Vec::new(), None, |ptr, len| {
                        assert!(len >= 1280 * 720 * 3 / 2);
                        unsafe { ptr.write_bytes(128, 1280 * 720 * 3 / 2) };
                        Ok(())
                    })
                    .unwrap();
                assert!(!data.is_empty());
                assert!(!refresh || key);
            }
        })
        .join()
        .unwrap();
    }
}
