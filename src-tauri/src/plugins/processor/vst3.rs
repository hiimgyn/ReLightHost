//! VST3 audio processor — uses the `vst3` crate (ComPtr / ComWrapper / Interface).
//!
//! CRITICAL: VST3 plugins often use COM internally (D2D, DirectWrite on Windows).
//! Every thread that accesses VST3 interfaces must have COM initialized.
//! This module ensures COM is initialized on the audio thread before calling process().

#[cfg(target_os = "windows")]
mod win {
    use anyhow::{anyhow, Result};
    use libloading::{Library, Symbol};
    use std::ffi::c_void;
    use std::ptr;
    use std::time::{Duration, Instant};
    use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
    use std::sync::Arc;
    use windows_sys::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};

    use vst3::Steinberg::{
        kNotImplemented, kResultOk, IBStream, IBStreamTrait, IPluginFactory, IPluginFactoryTrait,
        IPluginFactory3, IPluginFactory3Trait, IPluginBaseTrait, PClassInfo,
    };
    use vst3::Steinberg::Vst::
        {BusDirections_::{kInput, kOutput},
        AudioBusBuffers, AudioBusBuffers__type0,
        IAudioProcessor, IAudioProcessorTrait,
        IComponent, IComponentTrait,
        IConnectionPoint, IConnectionPointTrait,
        IEditController, IEditControllerTrait,
        IEventList,
        MediaTypes_::{kAudio, kEvent},
        ParameterInfo, ParameterInfo_::ParameterFlags_::{kIsHidden, kIsReadOnly},
        ProcessContext,
        ProcessContext_::StatesAndFlags_::{kBarPositionValid, kContTimeValid, kPlaying, kProjectTimeMusicValid, kTempoValid, kTimeSigValid},
        ProcessData,
        ProcessModes_::kRealtime,
        ProcessSetup,
        SymbolicSampleSizes_::kSample32,
    };
    use vst3::{Class, ComPtr, ComWrapper, Interface};
    use vst3::Steinberg::Vst::IComponentHandler;
    use crate::plugins::processor::vst3_host::{host_context, take_latency_changed, HostComponentHandler, HostEventList, HostParameterChanges, PendingParams, PENDING_CAPACITY};
    use crate::plugins::core::{crash_protection::guard_native, transport};
    use crate::plugins::types::{ParameterView, PluginParameter};
    use super::{pack_state, unpack_state};

    // ──────────────────────────────────────────────────────────────────
    // COM initialization per-thread (CRITICAL for VST3 plugin stability)
    // ──────────────────────────────────────────────────────────────────
    thread_local! {
        /// COM initialized on this thread with MULTITHREADED apartment
        static COM_INITIALIZED: std::cell::RefCell<bool> = const { std::cell::RefCell::new(false) };
    }

    // Milliseconds since UNIX_EPOCH; 0 means no global block.
    static GLOBAL_PROCESS_BLOCK_UNTIL_MS: AtomicU64 = AtomicU64::new(0);

    fn now_epoch_ms() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0)
    }

    pub fn set_global_process_block_ms(block_ms: u64) {
        if block_ms == 0 {
            GLOBAL_PROCESS_BLOCK_UNTIL_MS.store(0, Ordering::Release);
            return;
        }
        let until = now_epoch_ms().saturating_add(block_ms);
        GLOBAL_PROCESS_BLOCK_UNTIL_MS.store(until, Ordering::Release);
        log::warn!("{} Global VST3 process guard enabled for {} ms", crate::core::threading::thread_prefix("plugin/vst3/guard"), block_ms);
    }

    pub fn is_vst3_settling() -> bool {
        let until = GLOBAL_PROCESS_BLOCK_UNTIL_MS.load(Ordering::Relaxed);
        until != 0 && now_epoch_ms() < until
    }

    /// Ensure COM is initialized on the current thread with MULTITHREADED model.
    /// Safe to call multiple times — only initializes once per thread.
    /// Returns true if COM was just initialized, false if already initialized.
    #[inline]
    fn ensure_com_initialized() -> bool {
        COM_INITIALIZED.with(|initialized| {
            let mut inited = initialized.borrow_mut();
            if !*inited {
                unsafe {
                    let hr = CoInitializeEx(ptr::null(), COINIT_MULTITHREADED as u32);
                    // hr == 0 (S_OK) means COM is now initialized
                    // hr == 1 (S_FALSE) means COM was already initialized on this thread
                    // hr == 0x80010106 (RPC_E_CHANGED_MODE) means COM is already
                    // initialized on this thread with a different apartment model.
                    // This is still a valid COM context for plugin calls.
                    if hr == 0 || hr == 1 || hr == 0x80010106u32 as i32 {
                        *inited = true;
                        if hr == 0x80010106u32 as i32 {
                            log::debug!("{} COM already initialized on thread (different apartment)", crate::core::threading::thread_prefix("plugin/vst3/com"));
                        } else {
                            log::debug!("{} COM initialized on thread with MULTITHREADED model", crate::core::threading::thread_prefix("plugin/vst3/com"));
                        }
                    } else {
                        log::warn!("{} CoInitializeEx failed with hr={:#010x}; proceeding anyway", crate::core::threading::thread_prefix("plugin/vst3/com"), hr as u32);
                        *inited = true; // Mark as attempted to avoid repeated failures
                    }
                }
            }
            *inited
        })
    }

    //  IBStream implementation 
    // IBStreamTrait requires &self (not &mut self), so we use Cell/RefCell for
    // interior mutability.
    struct RustIBStream {
        buf: std::cell::RefCell<Vec<u8>>,
        pos: std::cell::Cell<usize>,
    }

    impl RustIBStream {
        fn write_stream() -> Self {
            Self { buf: std::cell::RefCell::new(Vec::new()), pos: std::cell::Cell::new(0) }
        }
        fn read_stream(data: Vec<u8>) -> Self {
            Self { buf: std::cell::RefCell::new(data), pos: std::cell::Cell::new(0) }
        }
    }

    impl Class for RustIBStream {
        type Interfaces = (IBStream,);
    }

    #[allow(non_snake_case)]
    impl IBStreamTrait for RustIBStream {
        unsafe fn read(&self, buffer: *mut c_void, numBytes: i32, numBytesRead: *mut i32) -> i32 {
            let borrow = self.buf.borrow();
            let n = numBytes.max(0) as usize;
            let avail = borrow.len().saturating_sub(self.pos.get());
            let to_read = n.min(avail);
            if to_read > 0 {
                ptr::copy_nonoverlapping(
                    borrow[self.pos.get()..].as_ptr(),
                    buffer as *mut u8,
                    to_read,
                );
                self.pos.set(self.pos.get() + to_read);
            }
            if !numBytesRead.is_null() { *numBytesRead = to_read as i32; }
            0
        }

        unsafe fn write(&self, buffer: *mut c_void, numBytes: i32, numBytesWritten: *mut i32) -> i32 {
            let mut borrow = self.buf.borrow_mut();
            let n = numBytes.max(0) as usize;
            if n == 0 || buffer.is_null() {
                if !numBytesWritten.is_null() { *numBytesWritten = 0; }
                return 0;
            }
            let pos = self.pos.get();
            let end = pos + n;
            if end > borrow.len() { borrow.resize(end, 0); }
            ptr::copy_nonoverlapping(buffer as *const u8, borrow[pos..end].as_mut_ptr(), n);
            self.pos.set(end);
            if !numBytesWritten.is_null() { *numBytesWritten = n as i32; }
            0
        }

        unsafe fn seek(&self, pos: i64, mode: i32, result: *mut i64) -> i32 {
            let len = self.buf.borrow().len();
            let new_pos = match mode {
                0 => pos.max(0) as usize,               // kIBSeekSet
                1 => (self.pos.get() as i64 + pos).max(0) as usize, // kIBSeekCur
                2 => (len as i64 + pos).max(0) as usize, // kIBSeekEnd
                _ => return 0x80004005u32 as i32,
            };
            self.pos.set(new_pos);
            if !result.is_null() { *result = new_pos as i64; }
            0
        }

        unsafe fn tell(&self, pos: *mut i64) -> i32 {
            if !pos.is_null() { *pos = self.pos.get() as i64; }
            0
        }
    }

    // Serialises DLL load + factory calls with the scanner's in-process
    // probe (which runs off the plugin host thread) and the other formats'
    // loaders. Every VST3 load itself runs on the plugin host thread, so
    // loads never overlap each other.
    use crate::plugins::core::LIBRARY_LOAD_LOCK;

    //  Vst3Processor
    pub struct Vst3Processor {
        component:  ComPtr<IComponent>,
        audio_proc: ComPtr<IAudioProcessor>,
        /// Optional edit controller for parameter automation.
        /// Present for both single-component and separate-controller VST3 designs.
        controller: Option<ComPtr<IEditController>>,
        /// The controller is its own object (terminated separately).
        separate_controller: bool,
        /// Class id the component was created from (`.vstpreset` files name it).
        class_id: [u8; 16],
        /// Component ↔ controller connection points, connected at load.
        connection: Option<(ComPtr<IConnectionPoint>, ComPtr<IConnectionPoint>)>,
        /// setActive(1) succeeded.
        active: bool,
        /// Channels of the main input / output bus (0..=2; 0 = no such bus).
        in_channels: usize,
        out_channels: usize,
        in_l:       Vec<f32>,
        in_r:       Vec<f32>,
        /// Startup warmup window: skip process() briefly right after load.
        /// Some VST3 plugins crash if processed immediately after initialization.
        warmup_until: Instant,
        /// The warm-up is over (saves reading the clock on every block).
        warmed: bool,
        /// maxSamplesPerBlock negotiated with the plugin via setupProcessing.
        /// The VST3 spec forbids calling process() with more samples than this;
        /// fragile plugins (e.g. Supertone Clear, which uses fixed-size internal
        /// buffers for its ML inference) corrupt their own heap if that contract
        /// is violated, so callers must chunk to this size (see process_stereo).
        sample_rate: f64,
        max_block:  usize,
        /// Normalized edits for the processor — from the plugin's own GUI
        /// (IComponentHandler::performEdit) and from the host — delivered
        /// via ProcessData::inputParameterChanges on the next block.
        pending_params: PendingParams,
        param_changes: HostParameterChanges,
        /// Audio-thread scratch (pre-allocated): this block's edits, and
        /// those that didn't fit HostParameterChanges' capacity.
        param_scratch: Vec<(u32, f64)>,
        param_overflow: Vec<(u32, f64)>,
        /// Values the processor reports back (meters, gain reduction…) via
        /// ProcessData::outputParameterChanges; the host owes them to the
        /// controller, which the open editor does (plugins::gui::vst3).
        out_changes: HostParameterChanges,
        out_params: PendingParams,
        /// Empty event lists for process(): no MIDI, but never a null.
        _events: ComWrapper<HostEventList>,
        events_ptr: Option<ComPtr<IEventList>>,
        /// restartComponent flags not acted on yet (shared with the handler).
        restart: Arc<AtomicU32>,
        /// Kept alive for the controller, which holds a reference to it.
        _component_handler: Option<ComWrapper<HostComponentHandler>>,
        /// MUST be last: DLL must outlive all COM interface pointers above so that
        /// ComPtr::drop() (which calls Release() through the vtable) never fires
        /// after the DLL is unloaded.
        _lib:       Option<Library>,
    }

    // Safety: Vst3Processor owns the plugin instance; we never share it across
    // threads simultaneously.
    unsafe impl Send for Vst3Processor {}

    impl Vst3Processor {
        pub fn load(plugin_path: &str, sample_rate: f64, block_size: usize) -> Result<Self> {
            Self::load_class(plugin_path, 0, sample_rate, block_size)
        }

        /// Loads the `class_index`-th "Audio Module Class" in the file (a VST3
        /// module can contain several plugins).
        pub fn load_class(plugin_path: &str, class_index: u32, sample_rate: f64, block_size: usize) -> Result<Self> {
            // Some plugins call COM APIs during load/initialize.
            ensure_com_initialized();

            // Only DLL loading + factory + createInstance hold
            // LIBRARY_LOAD_LOCK (the Windows loader lock and a plugin's
            // DllMain/static initializers are the risk if a scanner probe
            // runs alongside); component.initialize() below — a heavy
            // plugin's slow part — runs without it, so a scan isn't held up.
            let (lib, factory, component, cid): (Library, ComPtr<IPluginFactory>, ComPtr<IComponent>, vst3::Steinberg::TUID) = {
                let _factory_guard = LIBRARY_LOAD_LOCK.lock();

                // Load DLL
                log::debug!("{} loading DLL for '{}'", crate::core::threading::thread_prefix("plugin/vst3/load"), plugin_path);
                // Older scan caches stored the bundle *directory* when the
                // binary was named `<Name>.vst3` — resolve it here too.
                let bin = std::path::Path::new(plugin_path);
                let bin = if bin.is_dir() {
                    crate::plugins::core::scanner::vst3_bundle_binary(bin)
                        .ok_or_else(|| anyhow!("'{}': VST3 bundle has no Contents/x86_64-win binary", plugin_path))?
                } else {
                    bin.to_path_buf()
                };
                if !bin.exists() {
                    return Err(anyhow!("plugin file not found (uninstalled or moved): {}", bin.display()));
                }
                // Same flags as the scanner: the plugin's own directory is
                // searched for its companion DLLs (needs an absolute path).
                let bin = std::path::absolute(&bin).unwrap_or(bin);
                let lib: Library = unsafe {
                    libloading::os::windows::Library::load_with_flags(&bin, libloading::os::windows::LOAD_WITH_ALTERED_SEARCH_PATH)
                }
                    .map(Into::into)
                    .map_err(|e| {
                        let os = std::error::Error::source(&e).map(|s| s.to_string()).unwrap_or_default();
                        anyhow!("Failed to load '{}': {} {}", bin.display(), e, os)
                    })?;

                // Optional InitDll (some plugins require it)
                type BoolFn = unsafe extern "system" fn() -> bool;
                if let Ok(init_dll) = unsafe { lib.get::<BoolFn>(b"InitDll\0") } {
                    if !unsafe { init_dll() } {
                        log::warn!("{} InitDll() returned false for '{}'", crate::core::threading::thread_prefix("plugin/vst3/load"), plugin_path);
                    }
                }

                // GetPluginFactory
                type GetPluginFactory = unsafe extern "system" fn() -> *mut IPluginFactory;
                let get_factory: Symbol<GetPluginFactory> = unsafe { lib.get(b"GetPluginFactory\0") }
                    .map_err(|_| anyhow!("'{}' has no GetPluginFactory export", plugin_path))?;
                let factory_ptr = unsafe { get_factory() };
                if factory_ptr.is_null() {
                    return Err(anyhow!("GetPluginFactory returned null for '{}'", plugin_path));
                }
                let factory = unsafe {
                    ComPtr::<IPluginFactory>::from_raw(factory_ptr)
                        .ok_or_else(|| anyhow!("Failed to wrap IPluginFactory"))?
                };
                if let Some(f3) = factory.cast::<IPluginFactory3>() {
                    unsafe { f3.setHostContext(host_context()); }
                }

                // Find the class_index-th Audio Module Class CID
                let n = unsafe { factory.countClasses() };
                let mut audio_cids: Vec<vst3::Steinberg::TUID> = Vec::new();
                for i in 0..n {
                    let mut ci: PClassInfo = unsafe { std::mem::zeroed() };
                    if unsafe { factory.getClassInfo(i, &mut ci) } == kResultOk {
                        let cat: &[u8] = unsafe {
                            std::slice::from_raw_parts(ci.category.as_ptr() as *const u8, ci.category.len())
                        };
                        if cat.starts_with(b"Audio Module Class") {
                            audio_cids.push(ci.cid);
                        }
                    }
                }
                let cid = *audio_cids.get(class_index as usize).ok_or_else(|| {
                    anyhow!("'{}': no Audio Module Class #{} ({} found)", plugin_path, class_index, audio_cids.len())
                })?;

                // createInstance  IComponent (with FUnknown fallback)
                log::debug!("{} createInstance (IComponent) for '{}'", crate::core::threading::thread_prefix("plugin/vst3/load"), plugin_path);
                let mut component_ptr: *mut IComponent = ptr::null_mut();
                let result = unsafe {
                    factory.createInstance(
                        cid.as_ptr(),
                        IComponent::IID.as_ptr() as *const i8,
                        &mut component_ptr as *mut _ as *mut _,
                    )
                };

                let component: ComPtr<IComponent> = if result == kResultOk && !component_ptr.is_null() {
                    unsafe {
                        ComPtr::<IComponent>::from_raw(component_ptr)
                            .ok_or_else(|| anyhow!("Failed to wrap IComponent"))?
                    }
                } else {
                    // Fallback: createInstance with FUnknown IID then QueryInterface
                    let mut raw_ptr: *mut vst3::Steinberg::FUnknown = ptr::null_mut();
                    let r2 = unsafe {
                        factory.createInstance(
                            cid.as_ptr(),
                            vst3::Steinberg::FUnknown::IID.as_ptr() as *const i8,
                            &mut raw_ptr as *mut _ as *mut _,
                        )
                    };
                    if r2 != kResultOk || raw_ptr.is_null() {
                        return Err(anyhow!(
                            "'{}': createInstance failed ({:#010x})",
                            plugin_path, result as u32
                        ));
                    }
                    let fu = unsafe {
                        ComPtr::<vst3::Steinberg::FUnknown>::from_raw(raw_ptr)
                            .ok_or_else(|| anyhow!("Failed to wrap FUnknown"))?
                    };
                    fu.cast::<IComponent>().ok_or_else(|| {
                        anyhow!("'{}': IComponent QueryInterface failed after FUnknown createInstance", plugin_path)
                    })?
                };

                // Tail expression: hand `lib`, `factory`, and `component` out
                // of the locked block as a tuple, instead of letting them
                // drop when the block ends — `lib` (the Library) must
                // outlive `component`, same as before this refactor (see the
                // existing `_lib: Option<Library>` field ordering / "MUST be
                // last" comment further down in this struct). `factory` is
                // needed again below for the separate-controller
                // createInstance call, which re-acquires the same lock for
                // that one call (see there for why).
                (lib, factory, component, cid)
            };

            // VST3 host order (SDK PlugProvider): initialize the component,
            // create + initialize the controller, connect them, sync the
            // controller from the component's state — all before bus setup,
            // setupProcessing and setActive. This instance is not in the
            // chain yet, so no audio callback can run into it meanwhile.
            log::debug!("{} calling initialize() for '{}'", crate::core::threading::thread_prefix("plugin/vst3/load"), plugin_path);
            let r = unsafe { component.initialize(host_context()) };
            if r != kResultOk {
                return Err(anyhow!("'{}': IComponent::initialize failed ({:#x})", plugin_path, r));
            }
            log::debug!("{} initialize() returned for '{}'", crate::core::threading::thread_prefix("plugin/vst3/load"), plugin_path);

            let Some(audio_proc) = component.cast::<IAudioProcessor>() else {
                unsafe { component.terminate(); }
                return Err(anyhow!("'{}' does not implement IAudioProcessor", plugin_path));
            };

            // Single-component design: IComponent itself implements
            // IEditController (initialized and terminated with it).
            // Separate-controller design: ask the component for its controller CID.
            let single = component.cast::<IEditController>();
            let separate_controller = single.is_none();
            let controller: Option<ComPtr<IEditController>> = {
                if let Some(ec) = single {
                    Some(ec)
                } else {
                    // Separate-controller: getControllerClassId + createInstance
                    let mut ctrl_cid: vst3::Steinberg::TUID = [0i8; 16];
                    let gc_ok = unsafe { component.getControllerClassId(&mut ctrl_cid) };
                    if gc_ok == kResultOk && ctrl_cid != [0i8; 16] {
                        let mut ec_ptr: *mut IEditController = ptr::null_mut();
                        // Same lock as the IComponent createInstance above —
                        // same risk category (factory method call into the
                        // plugin's own code), reacquired here since this one
                        // fires after component.initialize(), which runs
                        // deliberately unlocked (see that block's comment).
                        let r = {
                            let _factory_guard = LIBRARY_LOAD_LOCK.lock();
                            unsafe {
                                factory.createInstance(
                                    ctrl_cid.as_ptr(),
                                    IEditController::IID.as_ptr() as *const i8,
                                    &mut ec_ptr as *mut _ as *mut _,
                                )
                            }
                        };
                        if r == kResultOk && !ec_ptr.is_null() {
                            if let Some(ec) = unsafe { ComPtr::<IEditController>::from_raw(ec_ptr) } {
                                let ir = unsafe { ec.initialize(host_context()) };
                                if ir == kResultOk { Some(ec) } else {
                                    log::warn!("{} '{}': IEditController::initialize failed ({:#x})", crate::core::threading::thread_prefix("plugin/vst3/load"), plugin_path, ir);
                                    None
                                }
                            } else { None }
                        } else { None }
                    } else { None }
                }
            };
            if controller.is_none() {
                log::debug!("{} '{}': IEditController not available (parameter automation disabled)", crate::core::threading::thread_prefix("plugin/vst3/load"), plugin_path);
            }

            // From here on, Drop tears the plugin down (terminate etc.) on
            // any early return.
            let events = ComWrapper::new(HostEventList);
            let mut this = Self {
                _lib: Some(lib),
                component,
                audio_proc,
                controller,
                separate_controller,
                class_id: cid.map(|b| b as u8),
                connection: None,
                active: false,
                in_channels: 2,
                out_channels: 2,
                in_l: vec![0.0f32; block_size.max(4096)],
                in_r: vec![0.0f32; block_size.max(4096)],
                warmup_until: Instant::now() + Duration::from_millis(1500),
                warmed: false,
                sample_rate,
                max_block: block_size.max(1),
                pending_params: PendingParams::default(),
                param_changes: HostParameterChanges::new(),
                // Overflow holds at most PENDING_CAPACITY - CAPACITY, so both
                // fit their capacity and the audio thread never reallocates.
                param_scratch: Vec::with_capacity(PENDING_CAPACITY),
                param_overflow: Vec::with_capacity(PENDING_CAPACITY),
                out_changes: HostParameterChanges::new_output(),
                out_params: PendingParams::preallocated(),
                events_ptr: events.to_com_ptr::<IEventList>(),
                _events: events,
                restart: Arc::new(AtomicU32::new(0)),
                _component_handler: None,
            };

            if let Some(ctrl) = this.controller.clone() {
                let handler = ComWrapper::new(HostComponentHandler::new(this.pending_params.clone(), this.restart.clone()));
                if let Some(ptr) = handler.to_com_ptr::<IComponentHandler>() {
                    unsafe { ctrl.setComponentHandler(ptr.as_ptr()); }
                }
                this._component_handler = Some(handler);

                // Connect once, both ways (JUCE builds its parameter tree
                // and finds its processor here).
                if this.separate_controller {
                    if let (Some(comp_cp), Some(ctrl_cp)) = (
                        this.component.cast::<IConnectionPoint>(),
                        ctrl.cast::<IConnectionPoint>(),
                    ) {
                        unsafe {
                            comp_cp.connect(ctrl_cp.as_ptr());
                            ctrl_cp.connect(comp_cp.as_ptr());
                        }
                        this.connection = Some((comp_cp, ctrl_cp));
                    }
                }

                // The controller mirrors the component's state.
                let stream = ComWrapper::new(RustIBStream::write_stream());
                if let Some(s) = stream.to_com_ptr::<IBStream>() {
                    if unsafe { this.component.getState(s.as_ptr()) } == kResultOk {
                        stream.pos.set(0);
                        unsafe { ctrl.setComponentState(s.as_ptr()); }
                    }
                }
            }

            // Main buses only: ProcessData carries one input and one output
            // bus, so an active sidechain/aux bus would be read past the end.
            let (ai, ao) = unsafe {
                (this.component.getBusCount(kAudio, kInput), this.component.getBusCount(kAudio, kOutput))
            };
            let mut in_arr: u64 = 0x03; // stereo
            let mut out_arr: u64 = 0x03;
            let (num_in, num_out) = (ai.min(1), ao.min(1));
            let r = unsafe { this.audio_proc.setBusArrangements(&mut in_arr, num_in, &mut out_arr, num_out) };
            if r != kResultOk {
                // Keep what the plugin has (e.g. mono).
                unsafe {
                    if num_in > 0 { this.audio_proc.getBusArrangement(kInput, 0, &mut in_arr); }
                    if num_out > 0 { this.audio_proc.getBusArrangement(kOutput, 0, &mut out_arr); }
                }
                log::info!("{} '{}': stereo rejected, using bus arrangement in={:#x} out={:#x}", crate::core::threading::thread_prefix("plugin/vst3/load"), plugin_path, in_arr, out_arr);
            }
            this.in_channels = if num_in > 0 { in_arr.count_ones() as usize } else { 0 };
            this.out_channels = if num_out > 0 { out_arr.count_ones() as usize } else { 0 };
            if this.in_channels > 2 || this.out_channels > 2 || this.out_channels == 0 {
                return Err(anyhow!(
                    "'{}': unsupported main bus layout ({} in / {} out channels)",
                    plugin_path, this.in_channels, this.out_channels
                ));
            }
            unsafe {
                let c = &this.component;
                for i in 0..ai { c.activateBus(kAudio, kInput, i, (i == 0) as u8); }
                for i in 0..ao { c.activateBus(kAudio, kOutput, i, (i == 0) as u8); }
                if c.getBusCount(kEvent, kInput) > 0 { c.activateBus(kEvent, kInput, 0, 1); }
            }

            let mut setup = ProcessSetup {
                processMode:        kRealtime,
                symbolicSampleSize: kSample32,
                maxSamplesPerBlock: block_size as i32,
                sampleRate:         sample_rate,
            };
            let r = unsafe { this.audio_proc.setupProcessing(&mut setup) };
            if r != kResultOk && r != kNotImplemented {
                return Err(anyhow!("'{}': setupProcessing({} Hz, {} samples) failed ({:#x})", plugin_path, sample_rate, block_size, r));
            }
            let r = unsafe { this.component.setActive(1) };
            if r != kResultOk && r != kNotImplemented {
                // Drop terminates it (never activated, so no setActive(0)).
                return Err(anyhow!("'{}': setActive(1) failed ({:#x})", plugin_path, r));
            }
            this.active = true;
            unsafe {
                // Often kNotImplemented; not an error.
                this.audio_proc.setProcessing(1);
            }

            log::info!("{} VST3 plugin loaded: '{}'", crate::core::threading::thread_prefix("plugin/vst3/load"), plugin_path);
            Ok(this)
        }

        /// Process one stereo block in-place.
        /// CRITICAL: Ensures COM is initialized on the audio thread before calling
        /// the plugin's process() function. This prevents crashes in plugins that
        /// use COM internally (like SuperTone which uses DirectWrite/D2D).
        ///
        /// `Ok(false)`: the block was left untouched (warm-up / settling), so
        /// the caller fades the plugin in once it starts processing.
        /// `Err(code)`: a native fault inside the plugin — never call it again.
        pub fn process_stereo(&mut self, left: &mut [f32], right: &mut [f32]) -> Result<bool, u32> {
            // Ensure COM is initialized on this audio thread with MULTITHREADED model
            ensure_com_initialized();

            // Backend startup guard window for fragile VST3 plugins.
            let guard_until = GLOBAL_PROCESS_BLOCK_UNTIL_MS.load(Ordering::Acquire);
            if guard_until != 0 && now_epoch_ms() < guard_until {
                return Ok(false);
            }

            // Startup warmup: pass-through briefly after plugin load.
            if !self.warmed {
                if Instant::now() < self.warmup_until {
                    return Ok(false);
                }
                self.warmed = true;
            }

            let total = left.len().min(right.len());
            if total == 0 { return Ok(true); }

            // Parameter edits since the last block (older overflow first so
            // newer values for the same id win).
            self.param_scratch.clear();
            self.param_scratch.append(&mut self.param_overflow);
            self.pending_params.try_drain_into(&mut self.param_scratch);
            if !self.param_scratch.is_empty() {
                self.param_changes.load(&self.param_scratch, &mut self.param_overflow);
            }

            // The host's ASIO/WASAPI callback size can vary at runtime (see
            // audio::manager's BufferSize::Default) and may exceed the
            // maxSamplesPerBlock negotiated at load(). Never hand the plugin
            // more samples per call than it was configured for.
            for (i, (start, end)) in chunk_bounds(total, self.max_block).enumerate() {
                // Changes go with the first chunk only (sample offset 0).
                let changes = if i == 0 && !self.param_changes.is_empty() {
                    self.param_changes.as_ptr()
                } else {
                    ptr::null_mut()
                };
                let done = self.process_chunk(&mut left[start..end], &mut right[start..end], changes, start);
                if done.is_err() {
                    self.param_changes.clear();
                    return done.map(|()| true);
                }
            }
            self.param_changes.clear();
            Ok(true)
        }

        fn process_chunk(
            &mut self,
            left: &mut [f32],
            right: &mut [f32],
            input_changes: *mut vst3::Steinberg::Vst::IParameterChanges,
            // Samples into the host block (for the transport position).
            offset: usize,
        ) -> Result<(), u32> {
            let n = left.len().min(right.len());
            if n == 0 { return Ok(()); }
            if self.in_l.len() < n { self.in_l.resize(n, 0.0); }
            if self.in_r.len() < n { self.in_r.resize(n, 0.0); }
            if self.in_channels == 1 {
                // A mono input bus gets both sides, not just the left.
                for ((m, l), r) in self.in_l[..n].iter_mut().zip(&left[..n]).zip(&right[..n]) {
                    *m = (l + r) * 0.5;
                }
            } else {
                self.in_l[..n].copy_from_slice(&left[..n]);
                self.in_r[..n].copy_from_slice(&right[..n]);
            }

            let in_ptrs:  [*mut f32; 2] = [self.in_l.as_mut_ptr(), self.in_r.as_mut_ptr()];
            let out_ptrs: [*mut f32; 2] = [left.as_mut_ptr(),      right.as_mut_ptr()];

            let mut in_bus = AudioBusBuffers {
                numChannels: self.in_channels as i32,
                silenceFlags: 0,
                __field0: AudioBusBuffers__type0 {
                    channelBuffers32: in_ptrs.as_ptr() as *mut *mut f32,
                },
            };
            let mut out_bus = AudioBusBuffers {
                numChannels: self.out_channels as i32,
                silenceFlags: 0,
                __field0: AudioBusBuffers__type0 {
                    channelBuffers32: out_ptrs.as_ptr() as *mut *mut f32,
                },
            };
            let events = self.events_ptr.as_ref().map_or(ptr::null_mut(), |e| e.as_ptr());
            let mut pd = ProcessData {
                processMode: kRealtime,
                symbolicSampleSize: kSample32,
                numSamples: n as i32,
                numInputs: (self.in_channels > 0) as i32,
                numOutputs: 1,
                inputs: &mut in_bus, outputs: &mut out_bus,
                inputParameterChanges: input_changes,
                outputParameterChanges: self.out_changes.as_ptr(),
                inputEvents: events,
                outputEvents: events,
                // Some plugins incorrectly assume processContext is non-null.
                processContext: ptr::null_mut(),
            };
            // Host transport: always playing at a fixed tempo (core::transport).
            let mut process_ctx: ProcessContext = unsafe { std::mem::zeroed() };
            let pos = transport::position() + offset as i64;
            let quarters = transport::quarters(pos, self.sample_rate);
            process_ctx.state = (kPlaying | kTempoValid | kTimeSigValid | kProjectTimeMusicValid | kBarPositionValid | kContTimeValid) as u32;
            process_ctx.sampleRate = self.sample_rate;
            process_ctx.projectTimeSamples = pos;
            process_ctx.continousTimeSamples = pos;
            process_ctx.projectTimeMusic = quarters;
            process_ctx.barPositionMusic = transport::bar_start(quarters);
            process_ctx.tempo = transport::tempo_bpm();
            process_ctx.timeSigNumerator = transport::TIME_SIG_NUM as i32;
            process_ctx.timeSigDenominator = transport::TIME_SIG_DENOM as i32;
            pd.processContext = &mut process_ctx;
            let audio_proc = &self.audio_proc;
            guard_native(&mut || unsafe {
                audio_proc.process(&mut pd);
            })?;
            if !self.out_changes.is_empty() {
                self.out_params.try_push_all(self.out_changes.values());
                self.out_changes.clear();
            }
            if self.out_channels == 1 {
                right[..n].copy_from_slice(&left[..n]);
            }
            Ok(())
        }

        /// Tells the plugin processing stopped and restarted, so it drops
        /// what its delay lines / tails held while it sat bypassed
        /// (IAudioProcessor::setProcessing — UI or processing thread, light).
        pub fn reset_processing(&self) {
            if self.active {
                unsafe {
                    self.audio_proc.setProcessing(0);
                    self.audio_proc.setProcessing(1);
                }
            }
        }

        /// Handles for the calls that may run alongside process() — state
        /// saves, parameter edits, the editor — so none of them needs the
        /// processor mutex and the audio thread never skips a block for them.
        /// Taken once, right after load.
        pub fn access(&self) -> Vst3Access {
            Vst3Access(Arc::new(AccessInner {
                component: self.component.clone(),
                audio_proc: self.audio_proc.clone(),
                controller: self.controller.clone(),
                separate_controller: self.separate_controller,
                class_id: self.class_id,
                pending_params: self.pending_params.clone(),
                out_params: self.out_params.clone(),
                restart: self.restart.clone(),
            }))
        }

        /// Restore plugin state (see `pack_state`) into the component and, as
        /// the VST3 host contract requires, the controller — so an open (or
        /// later-opened) editor shows the restored values.
        pub fn set_state(&self, data: &[u8]) {
            ensure_com_initialized();
            let (component, controller) = unpack_state(data);
            let stream = ComWrapper::new(RustIBStream::read_stream(component.to_vec()));
            let Some(ptr) = stream.to_com_ptr::<IBStream>() else { return };
            unsafe { self.component.setState(ptr.as_ptr()); }
            let Some(ctrl) = &self.controller else { return };
            stream.pos.set(0);
            unsafe { ctrl.setComponentState(ptr.as_ptr()); }
            if self.separate_controller && !controller.is_empty() {
                let stream = ComWrapper::new(RustIBStream::read_stream(controller.to_vec()));
                if let Some(ptr) = stream.to_com_ptr::<IBStream>() {
                    unsafe { ctrl.setState(ptr.as_ptr()); }
                }
            }
        }
    }

    /// See [`Vst3Processor::access`]. Every method is a UI-thread call: run
    /// them on the plugin host thread. Cloning it calls nothing in the plugin.
    #[derive(Clone)]
    pub struct Vst3Access(Arc<AccessInner>);

    struct AccessInner {
        component: ComPtr<IComponent>,
        audio_proc: ComPtr<IAudioProcessor>,
        controller: Option<ComPtr<IEditController>>,
        separate_controller: bool,
        class_id: [u8; 16],
        pending_params: PendingParams,
        out_params: PendingParams,
        restart: Arc<AtomicU32>,
    }
    // The interfaces are only called on the host thread; other threads just
    // hold or clone the Arc.
    unsafe impl Send for AccessInner {}
    unsafe impl Sync for AccessInner {}

    impl Vst3Access {
        /// The plugin's class id, as its factory reports it. Any thread.
        pub fn class_id(&self) -> [u8; 16] {
            self.0.class_id
        }

        /// Latency the plugin reports (IAudioProcessor::getLatencySamples).
        pub fn latency_samples(&self) -> u32 {
            unsafe { self.0.audio_proc.getLatencySamples() }
        }

        /// `true` once after the plugin announced a latency change
        /// (restartComponent(kLatencyChanged)). Any thread.
        pub fn take_latency_changed(&self) -> bool {
            take_latency_changed(&self.0.restart)
        }

        /// The edit controller and the processor's reported values
        /// (meters…) for the editor (plugins::gui::vst3).
        pub fn editor(&self) -> (Option<ComPtr<IEditController>>, PendingParams) {
            (self.0.controller.clone(), self.0.out_params.clone())
        }

        /// Set a parameter via IEditController::setParamNormalized.
        ///
        /// `normalized` must be in [0.0, 1.0].
        pub fn set_param_normalized(&self, param_id: u32, normalized: f64) {
            ensure_com_initialized();
            if let Some(ref ctrl) = self.0.controller {
                unsafe { ctrl.setParamNormalized(param_id, normalized); }
            }
            // The controller doesn't forward this to the processor — the
            // host does, on the next process() call.
            self.0.pending_params.push(param_id, normalized);
        }

        /// Snapshot the plugin state as raw bytes (see `pack_state`). Empty
        /// when the component reports a failure: a partial buffer must
        /// never replace the last good state.
        pub fn get_state(&self) -> Vec<u8> {
            ensure_com_initialized();
            let read = |get: &dyn Fn(*mut IBStream) -> i32| -> Option<Vec<u8>> {
                let stream = ComWrapper::new(RustIBStream::write_stream());
                let ptr = stream.to_com_ptr::<IBStream>()?;
                // ComWrapper<T>: Deref<Target = T>
                (get(ptr.as_ptr()) == kResultOk).then(|| stream.buf.take())
            };
            let Some(component) = read(&|s| unsafe { self.0.component.getState(s) }) else { return Vec::new() };
            // A single-component plugin's controller is the component.
            let controller = match &self.0.controller {
                Some(ctrl) if self.0.separate_controller => read(&|s| unsafe { ctrl.getState(s) }).unwrap_or_default(),
                _ => Vec::new(),
            };
            pack_state(component, &controller)
        }

        /// The controller's visible, writable parameters with their current
        /// values, normalized (min 0, max 1), and the plugin's own text for
        /// each value. Empty without a controller.
        pub fn parameters(&self) -> Vec<ParameterView> {
            ensure_com_initialized();
            let Some(ctrl) = &self.0.controller else { return Vec::new() };
            let count = unsafe { ctrl.getParameterCount() }.max(0);
            let mut out = Vec::new();
            for i in 0..count {
                let mut info: ParameterInfo = unsafe { std::mem::zeroed() };
                if unsafe { ctrl.getParameterInfo(i, &mut info) } != kResultOk {
                    continue;
                }
                if info.flags & (kIsHidden | kIsReadOnly) != 0 {
                    continue;
                }
                let value = unsafe { ctrl.getParamNormalized(info.id) };
                out.push(ParameterView {
                    param: PluginParameter {
                        id: info.id,
                        name: string128(&info.title),
                        value,
                        min: 0.0,
                        max: 1.0,
                        default: info.defaultNormalizedValue,
                    },
                    text: self.param_text(info.id, value),
                    unit: string128(&info.units),
                    steps: info.stepCount.max(0) as u32,
                });
            }
            out
        }

        /// The plugin's text for `normalized` (IEditController::
        /// getParamStringByValue); empty if it has none.
        pub fn param_text(&self, param_id: u32, normalized: f64) -> String {
            ensure_com_initialized();
            let Some(ctrl) = &self.0.controller else { return String::new() };
            let mut text: vst3::Steinberg::Vst::String128 = [0; 128];
            if unsafe { ctrl.getParamStringByValue(param_id, normalized, &mut text) } != kResultOk {
                return String::new();
            }
            string128(&text)
        }
    }

    /// A VST3 `String128` (UTF-16, NUL-terminated unless full) as a String.
    fn string128(text: &vst3::Steinberg::Vst::String128) -> String {
        let len = text.iter().position(|&c| c == 0).unwrap_or(text.len());
        String::from_utf16_lossy(&text[..len]).trim().to_string()
    }

    /// Ends a plugin's life in VST3 order (SDK PlugProvider): stop, inactive,
    /// disconnect, drop the handler, terminate controller, then component.
    struct Teardown {
        component: ComPtr<IComponent>,
        audio_proc: ComPtr<IAudioProcessor>,
        controller: Option<ComPtr<IEditController>>,
        separate_controller: bool,
        connection: Option<(ComPtr<IConnectionPoint>, ComPtr<IConnectionPoint>)>,
        active: bool,
        /// Outlives `setComponentHandler(null)` (the controller holds it
        /// until then), also when the teardown is posted.
        _handler: Option<ComWrapper<HostComponentHandler>>,
    }
    // Only moved to the host thread to run there.
    unsafe impl Send for Teardown {}

    impl Teardown {
        fn run(self) {
            unsafe {
                if self.active {
                    self.audio_proc.setProcessing(0);
                    self.component.setActive(0);
                }
                if let Some((comp_cp, ctrl_cp)) = &self.connection {
                    comp_cp.disconnect(ctrl_cp.as_ptr());
                    ctrl_cp.disconnect(comp_cp.as_ptr());
                }
                if let Some(ctrl) = &self.controller {
                    ctrl.setComponentHandler(ptr::null_mut());
                    if self.separate_controller {
                        ctrl.terminate();
                    }
                }
                self.component.terminate();
            }
        }
    }

    impl Drop for Vst3Processor {
        fn drop(&mut self) {
            // PluginInstance::drop has closed the editor (or leaked this
            // processor if it could not). terminate() runs on the thread
            // that created the plugin; dropped elsewhere (rare: a late
            // audio-thread reference), it is posted there. The clones keep
            // the objects alive until then.
            let teardown = Teardown {
                component: self.component.clone(),
                audio_proc: self.audio_proc.clone(),
                controller: self.controller.clone(),
                separate_controller: self.separate_controller,
                connection: self.connection.take(),
                active: self.active,
                _handler: self._component_handler.take(),
            };
            if crate::core::host_thread::is_host_thread() {
                teardown.run();
            } else {
                crate::core::host_thread::post(move || teardown.run());
            }

            // Stability > reclamation: keep plugin DLL loaded until process exit.
            // This avoids heap corruption/use-after-free in plugins that keep
            // background threads alive briefly after host teardown.
            if let Some(lib) = self._lib.take() {
                std::mem::forget(lib);
            }
        }
    }

    /// Split `[0, total)` into contiguous `(start, end)` ranges no larger than
    /// `max_block`, so process_stereo never violates a plugin's maxSamplesPerBlock.
    fn chunk_bounds(total: usize, max_block: usize) -> impl Iterator<Item = (usize, usize)> {
        let max_block = max_block.max(1);
        (0..total).step_by(max_block).map(move |start| (start, (start + max_block).min(total)))
    }

    #[cfg(test)]
    mod chunk_tests {
        use super::chunk_bounds;

        #[test]
        fn covers_whole_range_without_gaps_or_overlaps() {
            for (total, max_block) in [(0, 512), (100, 512), (512, 512), (1000, 512), (2049, 1024)] {
                let bounds: Vec<_> = chunk_bounds(total, max_block).collect();
                let mut expected_start = 0;
                for (start, end) in &bounds {
                    assert_eq!(*start, expected_start);
                    assert!(end - start <= max_block);
                    expected_start = *end;
                }
                assert_eq!(expected_start, total);
            }
        }
    }
}

/// Saved state = the component's blob, or — when a separate controller
/// has state of its own (editor size, A/B slots…) — this header, the
/// component blob's length (u64 LE), the component blob, the controller
/// blob. A blob without the header is a bare component state (every
/// session saved before the controller was included).
const STATE_MAGIC: &[u8; 8] = b"RLV3CS01";

fn pack_state(component: Vec<u8>, controller: &[u8]) -> Vec<u8> {
    if controller.is_empty() {
        return component;
    }
    let mut out = Vec::with_capacity(16 + component.len() + controller.len());
    out.extend_from_slice(STATE_MAGIC);
    out.extend_from_slice(&(component.len() as u64).to_le_bytes());
    out.extend_from_slice(&component);
    out.extend_from_slice(controller);
    out
}

/// (component blob, controller blob — empty if none was saved).
fn unpack_state(data: &[u8]) -> (&[u8], &[u8]) {
    if let Some(rest) = data.strip_prefix(STATE_MAGIC) {
        if let Some((len, blobs)) = rest.split_first_chunk::<8>() {
            if let Some(parts) = usize::try_from(u64::from_le_bytes(*len)).ok().and_then(|n| blobs.split_at_checked(n)) {
                return parts;
            }
        }
    }
    (data, &[])
}

/// A Steinberg `.vstpreset` file's parts (borrowed from the file's bytes).
#[derive(Debug, PartialEq)]
pub struct VstPreset<'a> {
    /// Class id of the plugin the preset is for: 32 hex digits.
    pub class_id: &'a str,
    /// 'Comp' chunk: the component's state.
    pub component: &'a [u8],
    /// 'Cont' chunk: the edit controller's state (empty if the file has none).
    pub controller: &'a [u8],
}

/// Parses the `.vstpreset` container (VST3 SDK, vstpresetfile.h), all
/// integers little-endian:
///   header  'VST3' | version i32 | class id, 32 ASCII chars | chunk-list offset i64
///   list    'List' | entry count i32 | entries: id (4 chars) | data offset i64 | size i64
/// Offsets count from the start of the file.
pub fn parse_vstpreset(data: &[u8]) -> Result<VstPreset<'_>, String> {
    const HEADER: usize = 48;
    const ENTRY: usize = 20;
    let int = |at: usize, len: usize| -> Option<u64> {
        let bytes = data.get(at..at.checked_add(len)?)?;
        let mut le = [0u8; 8];
        le[..len].copy_from_slice(bytes);
        Some(u64::from_le_bytes(le))
    };
    // An i64 offset/size as a position in `data` (negative or oversized: none).
    let pos = |at: usize| int(at, 8).and_then(|v| usize::try_from(v).ok());
    if data.len() < HEADER || &data[..4] != b"VST3" {
        return Err("not a .vstpreset file (no 'VST3' header)".into());
    }
    let class_id = std::str::from_utf8(&data[8..40])
        .ok()
        .filter(|id| id.bytes().all(|b| b.is_ascii_hexdigit()))
        .ok_or("the .vstpreset class id is not 32 hex digits")?;
    let truncated = "the .vstpreset file is truncated or damaged";
    let list = pos(40).filter(|&at| at >= HEADER).ok_or(truncated)?;
    if data.get(list..list.saturating_add(4)) != Some(b"List") {
        return Err(truncated.into());
    }
    let count = int(list + 4, 4).ok_or(truncated)? as usize;
    let entries = list + 8;
    if count > data.len().saturating_sub(entries) / ENTRY {
        return Err(truncated.into());
    }
    let (mut component, mut controller) = (None, None);
    for entry in (0..count).map(|i| entries + i * ENTRY) {
        let chunk = pos(entry + 4)
            .zip(pos(entry + 12))
            .and_then(|(at, size)| data.get(at..at.checked_add(size)?))
            .ok_or(truncated)?;
        match &data[entry..entry + 4] {
            b"Comp" => component = Some(chunk),
            b"Cont" => controller = Some(chunk),
            _ => {} // 'Info', 'Prog': not state
        }
    }
    Ok(VstPreset {
        class_id,
        component: component.ok_or("the .vstpreset file has no component state ('Comp' chunk)")?,
        controller: controller.unwrap_or_default(),
    })
}

/// Whether a `.vstpreset` class id names the plugin class `cid` (its bytes
/// as the factory reports them). The file holds `FUID::toString`: on
/// Windows the GUID's first three fields print as integers (bytes
/// 3 2 1 0, 5 4, 7 6), elsewhere the 16 bytes in order — either is accepted.
pub fn vstpreset_class_matches(class_id: &str, cid: &[u8; 16]) -> bool {
    let hex = |order: [usize; 16]| order.iter().map(|&i| format!("{:02X}", cid[i])).collect::<String>();
    class_id.eq_ignore_ascii_case(&hex([3, 2, 1, 0, 5, 4, 7, 6, 8, 9, 10, 11, 12, 13, 14, 15]))
        || class_id.eq_ignore_ascii_case(&hex(std::array::from_fn(|i| i)))
}

/// A parsed `.vstpreset` as the state blob `Vst3Processor::set_state` takes.
pub fn vstpreset_state(preset: &VstPreset) -> Vec<u8> {
    pack_state(preset.component.to_vec(), preset.controller)
}

#[cfg(target_os = "windows")]
pub use win::{Vst3Access, Vst3Processor};
#[cfg(target_os = "windows")]
pub use win::set_global_process_block_ms;
#[cfg(target_os = "windows")]
pub use win::is_vst3_settling;

/// Stub for non-Windows platforms.
#[cfg(not(target_os = "windows"))]
pub struct Vst3Processor;

#[cfg(not(target_os = "windows"))]
impl Vst3Processor {
    pub fn load(_plugin_path: &str, _sample_rate: f64, _block_size: usize) -> anyhow::Result<Self> {
        Err(anyhow::anyhow!("VST3 audio processing is only supported on Windows"))
    }
    pub fn load_class(_plugin_path: &str, _class_index: u32, _sample_rate: f64, _block_size: usize) -> anyhow::Result<Self> {
        Err(anyhow::anyhow!("VST3 audio processing is only supported on Windows"))
    }
    pub fn process_stereo(&mut self, _left: &mut [f32], _right: &mut [f32]) -> Result<bool, u32> { Ok(false) }
    pub fn reset_processing(&self) {}
    pub fn access(&self) -> Vst3Access { Vst3Access }
    pub fn set_state(&self, _data: &[u8]) {}
}

/// Stub for non-Windows platforms.
#[cfg(not(target_os = "windows"))]
#[derive(Clone)]
pub struct Vst3Access;

#[cfg(not(target_os = "windows"))]
impl Vst3Access {
    pub fn latency_samples(&self) -> u32 { 0 }
    pub fn take_latency_changed(&self) -> bool { false }
    pub fn set_param_normalized(&self, _param_id: u32, _normalized: f64) {}
    pub fn get_state(&self) -> Vec<u8> { Vec::new() }
    pub fn parameters(&self) -> Vec<crate::plugins::types::ParameterView> { Vec::new() }
    pub fn param_text(&self, _param_id: u32, _normalized: f64) -> String { String::new() }
    pub fn class_id(&self) -> [u8; 16] { [0; 16] }
}

#[cfg(not(target_os = "windows"))]
pub fn set_global_process_block_ms(_block_ms: u64) {}

#[cfg(not(target_os = "windows"))]
pub fn is_vst3_settling() -> bool { false }

#[cfg(test)]
mod state_tests {
    use super::*;

    #[test]
    fn controller_state_round_trips_and_old_blobs_still_load() {
        let packed = pack_state(b"component".to_vec(), b"ctrl");
        assert_eq!(unpack_state(&packed), (&b"component"[..], &b"ctrl"[..]));
        // No controller state: saved exactly as before.
        assert_eq!(pack_state(b"component".to_vec(), b""), b"component");
        // A session from before the header existed is a bare component blob.
        assert_eq!(unpack_state(b"VstW\x00old"), (&b"VstW\x00old"[..], &b""[..]));
        // A damaged header is not trusted.
        assert_eq!(unpack_state(&packed[..12]), (&packed[..12], &b""[..]));
        let mut too_long = packed.clone();
        too_long[8] = 0xff;
        assert_eq!(unpack_state(&too_long).1, b"");
    }

    /// A `.vstpreset` as the SDK's PresetFile writes it: header, chunk data, chunk list.
    fn vstpreset(class_id: &str, chunks: &[(&[u8; 4], &[u8])]) -> Vec<u8> {
        let mut file = b"VST3".to_vec();
        file.extend(1i32.to_le_bytes());
        file.extend(class_id.as_bytes());
        file.extend(0i64.to_le_bytes()); // list offset, patched below
        let mut entries = Vec::new();
        for (id, data) in chunks {
            entries.extend(*id);
            entries.extend((file.len() as i64).to_le_bytes());
            entries.extend((data.len() as i64).to_le_bytes());
            file.extend(*data);
        }
        let list = (file.len() as i64).to_le_bytes();
        file[40..48].copy_from_slice(&list);
        file.extend(b"List");
        file.extend((chunks.len() as i32).to_le_bytes());
        file.extend(entries);
        file
    }

    const CLASS: &str = "56535453704D6176616C68616C6C6173";

    #[test]
    fn vstpreset_chunks_are_found_and_packed_like_a_saved_state() {
        let file = vstpreset(CLASS, &[(b"Comp", b"component"), (b"Cont", b"ctrl"), (b"Info", b"<xml/>")]);
        let preset = parse_vstpreset(&file).unwrap();
        assert_eq!(preset, VstPreset { class_id: CLASS, component: b"component", controller: b"ctrl" });
        assert_eq!(vstpreset_state(&preset), pack_state(b"component".to_vec(), b"ctrl"));

        let no_controller = vstpreset(CLASS, &[(b"Comp", b"only")]);
        let preset = parse_vstpreset(&no_controller).unwrap();
        assert_eq!((preset.component, preset.controller), (&b"only"[..], &b""[..]));
        assert_eq!(vstpreset_state(&preset), b"only", "a bare component state");
    }

    #[test]
    fn truncated_or_corrupt_vstpreset_files_are_rejected_not_read_out_of_bounds() {
        let good = vstpreset(CLASS, &[(b"Comp", b"component"), (b"Cont", b"ctrl")]);
        for cut in 0..good.len() {
            assert!(parse_vstpreset(&good[..cut]).is_err(), "accepted a file cut at {cut} of {}", good.len());
        }
        let patched = |at: usize, bytes: &[u8]| {
            let mut file = good.clone();
            file[at..at + bytes.len()].copy_from_slice(bytes);
            parse_vstpreset(&file).map(|_| ())
        };
        let list = good.len() - 8 - 2 * 20;
        assert!(patched(0, b"RIFF").is_err(), "wrong magic");
        assert!(patched(8, b"zz").is_err(), "class id not hex");
        assert!(patched(40, &i64::MAX.to_le_bytes()).is_err(), "list offset past the end");
        assert!(patched(40, &(-1i64).to_le_bytes()).is_err(), "negative list offset");
        assert!(patched(40, &0i64.to_le_bytes()).is_err(), "list offset inside the header");
        assert!(patched(list, b"Lost").is_err(), "no list id");
        assert!(patched(list + 4, &i32::MAX.to_le_bytes()).is_err(), "more entries than the file holds");
        assert!(patched(list + 4, &(-1i32).to_le_bytes()).is_err(), "negative entry count");
        assert!(patched(list + 8 + 4, &i64::MAX.to_le_bytes()).is_err(), "chunk offset past the end");
        assert!(patched(list + 8 + 12, &i64::MAX.to_le_bytes()).is_err(), "chunk size overflows");
        assert!(patched(list + 8 + 12, &(-5i64).to_le_bytes()).is_err(), "negative chunk size");
        assert!(patched(list + 8, b"Xxxx").is_err(), "no component chunk");
        assert!(parse_vstpreset(&vstpreset(CLASS, &[(b"Cont", b"ctrl")])).is_err());
        assert!(parse_vstpreset(&vstpreset(CLASS, &[])).is_err());
    }

    #[test]
    fn vstpreset_class_id_is_compared_in_either_byte_order() {
        let cid: [u8; 16] = std::array::from_fn(|i| i as u8 + 1);
        assert!(vstpreset_class_matches("0403020106050807090A0B0C0D0E0F10", &cid), "Windows FUID::toString");
        assert!(vstpreset_class_matches("0102030405060708090a0b0c0d0e0f10", &cid), "plain byte order, any case");
        assert!(!vstpreset_class_matches("0102030405060708090A0B0C0D0E0F11", &cid));
    }
}

#[cfg(test)]
mod lock_tests {
    use parking_lot::Mutex;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::Arc;
    use std::thread;
    use std::time::Duration;

    /// Stands in for `LIBRARY_LOAD_LOCK` — same shape, defined here
    /// so this test compiles on non-Windows too. Proves the pattern Task 1
    /// step 3 wires into `load()`: while one thread holds the lock, a second
    /// thread attempting to acquire it must block until the first releases.
    fn test_lock() -> &'static Mutex<()> {
        static LOCK: Mutex<()> = Mutex::new(());
        &LOCK
    }

    #[test]
    fn second_acquirer_blocks_until_first_releases() {
        let in_critical_section = Arc::new(AtomicU32::new(0));
        let max_concurrent = Arc::new(AtomicU32::new(0));

        let mut handles = Vec::new();
        for _ in 0..8 {
            let in_cs = Arc::clone(&in_critical_section);
            let max_cs = Arc::clone(&max_concurrent);
            handles.push(thread::spawn(move || {
                let _guard = test_lock().lock();
                let now = in_cs.fetch_add(1, Ordering::SeqCst) + 1;
                max_cs.fetch_max(now, Ordering::SeqCst);
                thread::sleep(Duration::from_millis(5));
                in_cs.fetch_sub(1, Ordering::SeqCst);
            }));
        }
        for h in handles {
            h.join().unwrap();
        }

        assert_eq!(
            max_concurrent.load(Ordering::SeqCst),
            1,
            "more than one thread was inside the locked section at once"
        );
    }
}
