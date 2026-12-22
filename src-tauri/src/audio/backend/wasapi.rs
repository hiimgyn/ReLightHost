#![cfg(target_os = "windows")]

use windows::Win32::Media::Audio::{
    eCapture, eConsole, eRender, DEVICE_STATE, DEVICE_STATE_ACTIVE, EDataFlow, ERole, IMMDevice, IMMDeviceEnumerator, MMDeviceEnumerator,
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED, AUDCLNT_SHAREMODE_EXCLUSIVE, AUDCLNT_SHAREMODE_SHARED,
    AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
    AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, IAudioCaptureClient, IAudioClient, IAudioClient3, IAudioRenderClient,
    IMMNotificationClient, IMMNotificationClient_Vtbl, WAVEFORMATEX, WAVEFORMATEXTENSIBLE, WAVEFORMATEXTENSIBLE_0,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CLSCTX_ALL, COINIT_MULTITHREADED,
};
use windows::Win32::Foundation::{CloseHandle, E_NOINTERFACE, E_POINTER, HANDLE, PROPERTYKEY, S_OK, WAIT_OBJECT_0};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows::core::{Interface, GUID, HRESULT, PCWSTR};
use ringbuf::{HeapProd, HeapCons, traits::Producer};
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Once};
use crate::audio::drift::DriftReader;
use crate::audio::sample::{read_device_frames, write_device_frames, SampleFormat};
use crate::audio::mixer::{LegInfo, MixerState, StereoFrame, mirror_frames, read_frames, process_block, main_output_gate_open};

/// Decodes a COM-allocated wide string and frees the CoTaskMem allocation
/// the caller owns — `IMMDevice::GetId` and `PropVariantToStringAlloc` both
/// hand back a `PWSTR` the caller must release, and `windows-rs`'s `PWSTR`
/// has no `Drop` impl that does this automatically.
fn decode_and_free_pwstr(p: windows::core::PWSTR) -> Option<String> {
    let s = unsafe { p.to_string() }.ok();
    unsafe { CoTaskMemFree(Some(p.0 as *const _)) };
    s
}

pub struct WasapiDeviceInfo {
    pub id: String,
    pub name: String,
    pub is_default: bool,
    pub input_channels: usize,
    pub output_channels: usize,
}

fn ensure_com_initialized() {
    // Idempotent per-thread: CoInitializeEx returns S_FALSE (still Ok) if
    // already initialized on this thread; ignore "already initialized"
    // failures from a prior different concurrency model since enumeration
    // itself doesn't require a specific one beyond MULTITHREADED here.
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
}

/// Enumerates active WASAPI render (output) and capture (input) endpoints
/// via `IMMDeviceEnumerator`. Enumeration only — no stream is opened, so
/// channel counts are a conservative stereo default (see note below).
pub fn list_wasapi_devices() -> Vec<WasapiDeviceInfo> {
    ensure_com_initialized();
    let mut out = Vec::new();
    let enumerator: windows::core::Result<IMMDeviceEnumerator> =
        unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) };
    let Ok(enumerator) = enumerator else {
        return out;
    };

    for (flow, is_output) in [(eRender, true), (eCapture, false)] {
        let Ok(collection) = (unsafe { enumerator.EnumAudioEndpoints(flow, DEVICE_STATE_ACTIVE) })
        else {
            continue;
        };
        let default_id = unsafe { enumerator.GetDefaultAudioEndpoint(flow, eConsole) }
            .ok()
            .and_then(|d| unsafe { d.GetId() }.ok())
            .and_then(decode_and_free_pwstr);

        let count = unsafe { collection.GetCount() }.unwrap_or(0);
        for i in 0..count {
            let Ok(device) = (unsafe { collection.Item(i) }) else {
                continue;
            };
            let Ok(id_pwstr) = (unsafe { device.GetId() }) else {
                continue;
            };
            let Some(id) = decode_and_free_pwstr(id_pwstr) else {
                continue;
            };
            let name = device_friendly_name(&device).unwrap_or_else(|| "<unknown>".to_string());
            let is_default = default_id.as_deref() == Some(id.as_str());
            out.push(WasapiDeviceInfo {
                id,
                name,
                is_default,
                input_channels: if is_output { 0 } else { 2 },
                output_channels: if is_output { 2 } else { 0 },
            });
        }
    }
    out
}

fn device_friendly_name(device: &windows::Win32::Media::Audio::IMMDevice) -> Option<String> {
    use windows::Win32::Devices::Properties::DEVPKEY_Device_FriendlyName;
    use windows::Win32::System::Com::StructuredStorage::{PropVariantClear, PropVariantToStringAlloc};
    let store = unsafe { device.OpenPropertyStore(windows::Win32::System::Com::STGM_READ) }.ok()?;
    // GetValue's PROPVARIANT owns COM-allocated memory (e.g. the string
    // buffer behind its VT_LPWSTR variant) that must be released via
    // PropVariantClear regardless of what happens below — done via the
    // `mut` binding freed at the end of this function, not by any Drop impl.
    let mut prop = unsafe { store.GetValue(&DEVPKEY_Device_FriendlyName as *const _ as *const _) }.ok()?;
    let name = unsafe { PropVariantToStringAlloc(&prop) }
        .ok()
        .and_then(decode_and_free_pwstr);
    unsafe {
        let _ = PropVariantClear(&mut prop);
    }
    name
}

#[cfg(test)]
mod enum_tests {
    use super::*;

    #[test]
    fn list_wasapi_devices_returns_at_least_the_default_render_device() {
        // Every Windows dev/CI machine has at least a default render
        // endpoint (even if it's a dummy/HDMI one) — this is a real,
        // no-mock check that CoInitializeEx + enumeration succeed.
        let devices = list_wasapi_devices();
        assert!(
            devices.iter().any(|d| d.output_channels > 0),
            "expected at least one render endpoint"
        );
    }

    /// Real registration against this machine's audio service (no stream is
    /// opened): the object is accepted and unregisters cleanly.
    #[test]
    fn registers_with_the_real_enumerator_and_unregisters_on_drop() {
        let events = Arc::new(DeviceEvents::default());
        let watch = watch_devices(Arc::clone(&events), std::thread::current());
        assert!(watch.is_some(), "RegisterEndpointNotificationCallback refused the client");
        drop(watch);
        assert_eq!(Arc::strong_count(&events), 1, "Windows released its reference on unregister");
    }
}

// ---------------------------------------------------------------------
// Exclusive-mode duplex streams
// ---------------------------------------------------------------------

/// Rounds `frames` up to the next multiple of `alignment`. WASAPI exclusive
/// mode requires the buffer duration passed to `Initialize` to correspond
/// to a whole number of the driver's internal packet size in some cases;
/// when it doesn't, `Initialize` fails with `AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED`
/// and reports the actual required frame count via `GetBufferSize`, which
/// this helper is used to round up to.
#[allow(dead_code)]
fn align_frames_up(frames: u32, alignment: u32) -> u32 {
    if alignment == 0 {
        return frames;
    }
    frames.div_ceil(alignment) * alignment
}

/// Converts a frame count at `sample_rate` to 100ns `REFERENCE_TIME` units,
/// the unit `IAudioClient::Initialize`'s buffer-duration parameters use.
/// Rounds to the nearest unit (Microsoft's own documented formula adds half
/// a sample-period before truncating) rather than truncating outright —
/// truncating here can itself under-report the duration enough to trip
/// exclusive mode's alignment check.
fn frames_to_ref_time(frames: u32, sample_rate: u32) -> i64 {
    (frames as i64 * 10_000_000 + sample_rate as i64 / 2) / sample_rate as i64
}

/// Inverse of [`frames_to_ref_time`], rounded to the nearest frame.
fn ref_time_to_frames(ref_time: i64, sample_rate: u32) -> u32 {
    ((ref_time.max(0) * sample_rate as i64 + 5_000_000) / 10_000_000) as u32
}

/// What a leg reports: the `block` it runs at and the delay it adds — the
/// `buffered` frames it holds plus the stream latency the device reports
/// (`IAudioClient::GetStreamLatency`) when that query worked.
fn leg_info(block: u32, buffered: u32, stream_latency: Option<i64>, sample_rate: u32) -> LegInfo {
    LegInfo {
        buffer_frames: block,
        latency_frames: buffered + stream_latency.map_or(0, |t| ref_time_to_frames(t, sample_rate)),
    }
}

/// Frames a shared-mode render loop keeps queued in the endpoint buffer:
/// one engine `period` plus a margin for a late wake (half a period, at
/// least 2 ms) — but never less than the buffer size the user asked for,
/// which stays the knob that trades latency for safety, and never more than
/// the endpoint buffer holds. (The loop used to fill the whole endpoint
/// buffer, ~22 ms, whatever was asked.)
fn render_queue_frames(period: u32, requested: u32, buffer_frames: u32, sample_rate: u32) -> u32 {
    (period + (period / 2).max(sample_rate / 500)).max(requested).min(buffer_frames)
}

pub struct ExclusiveModeResult {
    pub exclusive: bool,
    pub fallback_reason: Option<String>,
    /// Which path engaged, for the log: mode, sample format, channels, period.
    pub detail: String,
}

const WAVE_FORMAT_IEEE_FLOAT: u16 = 3;
const WAVE_FORMAT_EXTENSIBLE: u16 = 0xFFFE;
const SUBTYPE_PCM: GUID = GUID::from_u128(0x00000001_0000_0010_8000_00aa00389b71);
const SUBTYPE_IEEE_FLOAT: GUID = GUID::from_u128(0x00000003_0000_0010_8000_00aa00389b71);

/// A sample format and channel layout to offer a device.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DeviceFormat {
    sample: SampleFormat,
    channels: u16,
    channel_mask: u32,
}

/// The device's shared-mode mix format, as far as this module cares.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct MixInfo {
    rate: u32,
    channels: u16,
    /// 0 when the format is not `WAVEFORMATEXTENSIBLE`.
    channel_mask: u32,
    float32: bool,
}

/// Speaker mask for `channels`: mono is front-centre, stereo front L/R;
/// wider layouts take the device's own mask when it names that many
/// speakers, else the first `channels` positions.
fn channel_mask_for(channels: u16, native_mask: u32) -> u32 {
    match channels {
        1 => 0x4,
        2 => 0x3,
        n if native_mask.count_ones() == n as u32 => native_mask,
        n => (1u32 << n.min(31)) - 1,
    }
}

/// Formats to offer for exclusive mode, best first: float32, 24-in-32,
/// packed 24-bit, 16-bit — each as stereo (mono for a mono device), then at
/// the device's own channel count for interfaces that only open at full width.
fn exclusive_candidates(native_channels: u16, native_mask: u32) -> Vec<DeviceFormat> {
    let narrow = if native_channels == 1 { 1 } else { 2 };
    let layouts = [Some(narrow), (native_channels > 2).then_some(native_channels)];
    [SampleFormat::F32, SampleFormat::I24In32, SampleFormat::I24, SampleFormat::I16]
        .into_iter()
        .flat_map(|sample| {
            layouts.into_iter().flatten().map(move |channels| DeviceFormat {
                sample,
                channels,
                channel_mask: channel_mask_for(channels, native_mask),
            })
        })
        .collect()
}

/// `WAVEFORMATEXTENSIBLE` for `format` at `sample_rate` — what exclusive
/// mode needs to tell 24-in-32 from 32-bit PCM and to name the speakers.
fn extensible_format(sample_rate: u32, format: DeviceFormat) -> WAVEFORMATEXTENSIBLE {
    let container_bits = (format.sample.bytes() * 8) as u16;
    let valid_bits = if format.sample == SampleFormat::I24In32 { 24 } else { container_bits };
    let block_align = format.channels * (container_bits / 8);
    WAVEFORMATEXTENSIBLE {
        Format: WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_EXTENSIBLE,
            nChannels: format.channels,
            nSamplesPerSec: sample_rate,
            nAvgBytesPerSec: sample_rate * block_align as u32,
            nBlockAlign: block_align,
            wBitsPerSample: container_bits,
            cbSize: 22,
        },
        Samples: WAVEFORMATEXTENSIBLE_0 { wValidBitsPerSample: valid_bits },
        dwChannelMask: format.channel_mask,
        SubFormat: if format.sample == SampleFormat::F32 { SUBTYPE_IEEE_FLOAT } else { SUBTYPE_PCM },
    }
}

/// Reads what matters of a mix format.
///
/// # Safety
/// `fmt` must point to a valid `WAVEFORMATEX`, followed by the rest of a
/// `WAVEFORMATEXTENSIBLE` when its tag and `cbSize` say so.
unsafe fn read_mix_info(fmt: *const WAVEFORMATEX) -> MixInfo {
    let f = unsafe { fmt.read_unaligned() };
    let (tag, bits, extra) = (f.wFormatTag, f.wBitsPerSample, f.cbSize);
    let ext = (tag == WAVE_FORMAT_EXTENSIBLE && extra >= 22)
        .then(|| unsafe { (fmt as *const WAVEFORMATEXTENSIBLE).read_unaligned() });
    let float_subtype = ext.is_some_and(|e| {
        let sub = e.SubFormat;
        sub == SUBTYPE_IEEE_FLOAT
    });
    MixInfo {
        rate: f.nSamplesPerSec,
        channels: f.nChannels,
        channel_mask: ext.map_or(0, |e| e.dwChannelMask),
        float32: bits == 32 && (tag == WAVE_FORMAT_IEEE_FLOAT || float_subtype),
    }
}

/// The engine period (frames) to ask `IAudioClient3` for, or `None` to stay
/// on the ordinary shared-mode path. A low-latency shared stream must use
/// the mix format as it is — no rate or format conversion — and is only
/// worth it when the engine offers a period below its default (most
/// third-party drivers do not).
fn low_latency_period(mix: MixInfo, sample_rate: u32, default_period: u32, min_period: u32) -> Option<u32> {
    (mix.float32 && mix.rate == sample_rate && mix.channels >= 1 && min_period > 0 && min_period < default_period)
        .then_some(min_period)
}

/// Builds a 32-bit float `WAVEFORMATEX` for the given channel count.
fn wave_format_for_channels(sample_rate: u32, channels: u16) -> WAVEFORMATEX {
    let bits_per_sample: u16 = 32;
    let block_align = channels * (bits_per_sample / 8);
    WAVEFORMATEX {
        wFormatTag: WAVE_FORMAT_IEEE_FLOAT,
        nChannels: channels,
        nSamplesPerSec: sample_rate,
        nAvgBytesPerSec: sample_rate * block_align as u32,
        nBlockAlign: block_align,
        wBitsPerSample: bits_per_sample,
        cbSize: 0,
    }
}

/// Queries the device's shared-mode mix format (`IAudioClient::GetMixFormat`,
/// callable before `Initialize`). `None` if the query fails.
fn query_mix(client: &IAudioClient) -> Option<MixInfo> {
    // SAFETY: on success `GetMixFormat` hands back a `CoTaskMemAlloc`'d
    // format that is read once and freed here, mirroring the
    // `decode_and_free_pwstr` ownership pattern used in this file.
    let fmt = unsafe { client.GetMixFormat() }.ok().filter(|p| !p.is_null())?;
    let mix = unsafe { read_mix_info(fmt) };
    unsafe { CoTaskMemFree(Some(fmt as *const _)) };
    Some(mix)
}

/// Resolves `device_id` to an `IMMDevice`. Kept separate from client
/// activation because the exclusive-mode retry protocol below needs to
/// `Activate` a FRESH `IAudioClient` from this same device more than once
/// (see `initialize_client`'s doc comment).
fn open_device(device_id: &str) -> anyhow::Result<IMMDevice> {
    // SAFETY: standard `IMMDeviceEnumerator`/`GetDevice` usage, identical to
    // `list_wasapi_devices`'s enumeration path elsewhere in this file.
    unsafe {
        let enumerator: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        let wide: Vec<u16> = device_id.encode_utf16().chain(std::iter::once(0)).collect();
        Ok(enumerator.GetDevice(PCWSTR(wide.as_ptr()))?)
    }
}

fn activate_audio_client(device: &IMMDevice) -> anyhow::Result<IAudioClient> {
    // SAFETY: `device` is a valid `IMMDevice`; activating `IAudioClient` on
    // it is the documented way to obtain one.
    unsafe { Ok(device.Activate::<IAudioClient>(CLSCTX_ALL, None)?) }
}

/// A stream as negotiated with the device.
struct Negotiated {
    client: IAudioClient,
    result: ExclusiveModeResult,
    format: SampleFormat,
    channels: u16,
    /// Engine period in frames, when the low-latency shared path set one.
    period_frames: Option<u32>,
}

/// Opens `device` the best way it allows:
/// 1. with `exclusive`, exclusive mode in the first format the device
///    accepts (see [`init_exclusive`]);
/// 2. shared mode at the engine's minimum period through `IAudioClient3`
///    (see [`init_shared_low_latency`]);
/// 3. ordinary shared mode ([`init_shared`]) — what every stream used before
///    the two above existed, and what any failure in them falls back to.
///
/// An `IAudioClient` can be `Initialize`d only once (a second call returns
/// `AUDCLNT_E_ALREADY_INITIALIZED`, even after a failure), so every attempt
/// activates its own fresh client from `device`.
fn initialize_client(
    device: &IMMDevice,
    requested_frames: u32,
    sample_rate: u32,
    exclusive: bool,
) -> anyhow::Result<Negotiated> {
    // A throwaway client, `Activate`d but never `Initialize`d: the mix
    // format, the period limits and the format probes all work on it.
    let probe = activate_audio_client(device)?;
    let mix = query_mix(&probe);
    let mut fallback_reason = None;

    if exclusive {
        match init_exclusive(device, &probe, mix, requested_frames, sample_rate) {
            Ok((client, format)) => {
                let result = ExclusiveModeResult {
                    exclusive: true,
                    fallback_reason: None,
                    detail: format!("exclusive, {:?}, {} ch", format.sample, format.channels),
                };
                return Ok(Negotiated { client, result, format: format.sample, channels: format.channels, period_frames: None });
            }
            Err(e) => fallback_reason = Some(format!("Exclusive mode unavailable ({e}); using shared mode")),
        }
    }
    drop(probe);

    if let Some((client, mix, period)) = init_shared_low_latency(device, sample_rate) {
        let result = ExclusiveModeResult {
            exclusive: false,
            fallback_reason,
            detail: format!("shared, IAudioClient3 period {period} frames, {} ch", mix.channels),
        };
        return Ok(Negotiated { client, result, format: SampleFormat::F32, channels: mix.channels, period_frames: Some(period) });
    }

    // Only a mono device is opened mono; anything else as stereo, the audio
    // engine converting to the mix format's channel count and rate.
    let channels = if mix.is_some_and(|m| m.channels == 1) { 1 } else { 2 };
    let client = init_shared(device, requested_frames, sample_rate, &wave_format_for_channels(sample_rate, channels))?;
    let result = ExclusiveModeResult { exclusive: false, fallback_reason, detail: format!("shared, engine default period, {channels} ch") };
    Ok(Negotiated { client, result, format: SampleFormat::F32, channels, period_frames: None })
}

/// Exclusive mode in the first of [`exclusive_candidates`] the device both
/// reports as supported (`IsFormatSupported`) and then initializes with. A
/// plain float32 `WAVEFORMATEX` — all this used to offer — is refused by most
/// drivers, whose native format is integer PCM.
fn init_exclusive(
    device: &IMMDevice,
    probe: &IAudioClient,
    mix: Option<MixInfo>,
    requested_frames: u32,
    sample_rate: u32,
) -> anyhow::Result<(IAudioClient, DeviceFormat)> {
    let (channels, mask) = mix.map_or((2, 0), |m| (m.channels, m.channel_mask));
    // Event-driven exclusive mode runs one buffer per period, and the
    // device has a minimum period: asking for less is refused outright.
    let mut min_period = 0i64;
    // SAFETY: valid on an un-initialized client; the out-pointer is a local.
    let _ = unsafe { probe.GetDevicePeriod(None, Some(&mut min_period)) };
    let period = frames_to_ref_time(requested_frames, sample_rate).max(min_period);

    let mut last_err = anyhow::anyhow!("the device accepts none of float32 / 24-in-32 / 24-bit / 16-bit PCM at {sample_rate} Hz");
    for candidate in exclusive_candidates(channels, mask) {
        let format = extensible_format(sample_rate, candidate);
        let format_ptr = &format as *const WAVEFORMATEXTENSIBLE as *const WAVEFORMATEX;
        // SAFETY: `format_ptr` points to a complete `WAVEFORMATEXTENSIBLE`
        // (`cbSize` 22) that outlives both calls below. Exclusive mode has
        // no "closest match", so that out-pointer must be null.
        if unsafe { probe.IsFormatSupported(AUDCLNT_SHAREMODE_EXCLUSIVE, format_ptr, None) } != S_OK {
            continue;
        }
        match init_exclusive_with(device, format_ptr, period, sample_rate) {
            Ok(client) => return Ok((client, candidate)),
            Err(e) => last_err = e,
        }
    }
    Err(last_err)
}

/// One exclusive-mode `Initialize` with `format`, retried once with the
/// driver-reported aligned buffer size on `AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED`.
/// Per Microsoft's documented recovery protocol the retry needs a fresh
/// client, while `GetBufferSize` is valid — and necessary — on the client
/// that just failed, to learn the corrected size.
fn init_exclusive_with(device: &IMMDevice, format: *const WAVEFORMATEX, period: i64, sample_rate: u32) -> anyhow::Result<IAudioClient> {
    let client = activate_audio_client(device)?;
    // SAFETY: `format` points to a valid format (see `init_exclusive`);
    // `client` is freshly activated and not yet initialized.
    let first = unsafe {
        client.Initialize(AUDCLNT_SHAREMODE_EXCLUSIVE, AUDCLNT_STREAMFLAGS_EVENTCALLBACK, period, period, format, None)
    };
    match first {
        Ok(()) => Ok(client),
        Err(e) if e.code() == AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED => {
            // SAFETY: documented as valid on the client that just failed
            // with this specific error.
            let aligned_frames = unsafe { client.GetBufferSize() }?;
            let aligned_period = frames_to_ref_time(aligned_frames, sample_rate);
            let retry_client = activate_audio_client(device)?;
            // SAFETY: as above, on a fresh client.
            unsafe {
                retry_client.Initialize(AUDCLNT_SHAREMODE_EXCLUSIVE, AUDCLNT_STREAMFLAGS_EVENTCALLBACK, aligned_period, aligned_period, format, None)
            }?;
            Ok(retry_client)
        }
        Err(e) => Err(e.into()),
    }
}

/// Shared mode at the engine's minimum period (Windows 10+, `IAudioClient3`)
/// instead of its 10 ms default. `None` — and nothing left behind — when the
/// interface is missing, the mix format or rate does not fit (see
/// [`low_latency_period`]), or the engine refuses (e.g. another app holds a
/// different period): the caller then uses [`init_shared`] as before.
fn init_shared_low_latency(device: &IMMDevice, sample_rate: u32) -> Option<(IAudioClient, MixInfo, u32)> {
    let client = activate_audio_client(device).ok()?;
    let client3: IAudioClient3 = client.cast().ok()?;
    // SAFETY: valid before `Initialize`; the returned format is freed below
    // on every path.
    let fmt = unsafe { client3.GetMixFormat() }.ok().filter(|p| !p.is_null())?;
    let negotiated = (|| {
        // SAFETY: `fmt` is the valid mix format just returned.
        let mix = unsafe { read_mix_info(fmt) };
        let (mut default_period, mut fundamental, mut min_period, mut max_period) = (0u32, 0u32, 0u32, 0u32);
        // SAFETY: `fmt` is valid and the four out-pointers are locals.
        unsafe { client3.GetSharedModeEnginePeriod(fmt, &mut default_period, &mut fundamental, &mut min_period, &mut max_period) }.ok()?;
        let period = low_latency_period(mix, sample_rate, default_period, min_period)?;
        // SAFETY: `fmt` is the engine's own mix format, the only one this
        // call takes; the event flag is the only stream flag it takes.
        unsafe { client3.InitializeSharedAudioStream(AUDCLNT_STREAMFLAGS_EVENTCALLBACK, period, fmt, None) }.ok()?;
        Some((mix, period))
    })();
    // SAFETY: `fmt` was allocated by `GetMixFormat` and is not used again.
    unsafe { CoTaskMemFree(Some(fmt as *const _)) };
    // `client` and `client3` are the same object: initialized through one,
    // used through the other.
    negotiated.map(|(mix, period)| (client, mix, period))
}

fn init_shared(
    device: &IMMDevice,
    requested_frames: u32,
    sample_rate: u32,
    format: &WAVEFORMATEX,
) -> anyhow::Result<IAudioClient> {
    let period = frames_to_ref_time(requested_frames, sample_rate);
    // A fresh client — an `IAudioClient` can be `Initialize`d only once, and
    // any exclusive-mode attempt before this already used its own.
    let client = activate_audio_client(device)?;
    // SAFETY: `format` is a validly-constructed `WAVEFORMATEX`; shared mode
    // requires `hnsperiodicity` of 0 (the engine picks its own period).
    // `AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY`
    // let the audio engine insert its own format-conversion APO — without
    // them, shared-mode `Initialize` requires our format to exactly match
    // the engine's current mix format (channel count and sample rate),
    // which fails outright on any device whose mix format differs (a
    // 5.1/7.1 mix format when we request stereo, or a different native
    // sample rate) — not an edge case in practice.
    unsafe {
        client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            AUDCLNT_STREAMFLAGS_EVENTCALLBACK | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
            period,
            0,
            format,
            None,
        )
    }
    .map_err(|e| anyhow::anyhow!("WASAPI shared-mode initialization failed: {e}"))?;
    Ok(client)
}

/// Owns a running WASAPI exclusive/shared-mode capture stream's real-time
/// thread and its `IAudioClient`. Signals the thread to stop and joins it
/// on drop; the thread itself stops the client and closes its event handle.
pub struct WasapiCaptureStream {
    stop_flag: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for WasapiCaptureStream {
    fn drop(&mut self) {
        self.stop_flag.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Everything a capture stream needs, produced by [`setup_capture`] — always
/// on the real-time thread that will go on to use it (see that function's
/// doc comment for why).
struct CaptureSetup {
    client: IAudioClient,
    capture: IAudioCaptureClient,
    event: HANDLE,
    format: SampleFormat,
    channels: u16,
    result: ExclusiveModeResult,
    info: LegInfo,
}

/// Performs ALL COM setup for a capture stream: resolving the device,
/// negotiating the format (including the mono-device `GetMixFormat` query),
/// creating the event, obtaining `IAudioCaptureClient`, and starting the
/// client.
///
/// MUST be called from the same thread that will go on to wait on the
/// returned event and call methods on the returned `client`/`capture` — NOT
/// from the thread that calls `start_capture`. `IAudioClient`/
/// `IAudioCaptureClient` wrap a COM interface pointer that is not `Send`
/// (COM interfaces can require apartment marshaling in general, and
/// `windows-core` does not special-case WASAPI's specific interfaces), so
/// moving one of these objects to a different thread after creating it —
/// even a thread that has also joined a compatible apartment — is not
/// something this module attempts. Calling this function ON the real-time
/// thread instead (which joins the same `COINIT_MULTITHREADED` apartment
/// via `ensure_com_initialized()` first) means every COM object it creates
/// simply never leaves the thread it was created on.
fn setup_capture(device_id: &str, buffer_size_frames: u32, sample_rate: u32, exclusive: bool) -> anyhow::Result<CaptureSetup> {
    let device = open_device(device_id)?;
    let Negotiated { client, result, format, channels, period_frames } =
        initialize_client(&device, buffer_size_frames, sample_rate, exclusive)?;

    // SAFETY: `CreateEventW` with all-`None`/`false` arguments creates an
    // anonymous, auto-reset-off, initially-unsignaled event; a valid
    // pattern for WASAPI's event-driven mode.
    let event = unsafe { CreateEventW(None, false, false, None) }?;
    let rest = (|| -> anyhow::Result<IAudioCaptureClient> {
        // SAFETY: `event` was just created above and is a valid event
        // handle; `client` has been `Initialize`d (exclusive or shared)
        // above.
        unsafe { client.SetEventHandle(event) }?;
        // SAFETY: requesting `IAudioCaptureClient` from an initialized
        // capture client is the documented way to obtain it.
        let capture: IAudioCaptureClient = unsafe { client.GetService() }?;
        // SAFETY: `client` is fully initialized and has a service + event
        // handle registered.
        unsafe { client.Start() }?;
        Ok(capture)
    })();

    match rest {
        Ok(capture) => {
            // Latency readout only; every query falls back to the request.
            // Capture hands over one period at a time: the whole buffer in
            // exclusive mode, the engine's period in shared mode.
            // SAFETY: `client` is initialized; the out-pointer is a valid local.
            let buffer_frames = unsafe { client.GetBufferSize() }.unwrap_or(buffer_size_frames);
            let mut period = 0i64;
            let period_frames = if result.exclusive {
                buffer_frames
            } else if let Some(frames) = period_frames {
                frames
            } else if unsafe { client.GetDevicePeriod(Some(&mut period), None) }.is_ok() && period > 0 {
                ref_time_to_frames(period, sample_rate)
            } else {
                buffer_frames
            };
            let info = leg_info(period_frames, period_frames, unsafe { client.GetStreamLatency() }.ok(), sample_rate);
            log::info!("WASAPI capture: {}, {period_frames} frames per packet", result.detail);
            Ok(CaptureSetup { client, capture, event, format, channels, result, info })
        }
        Err(e) => {
            // Close the event on every failure path past its creation, not
            // just on success.
            // SAFETY: `event` was created above by this function and has
            // not been handed to anything else yet on this failure path.
            unsafe {
                let _ = CloseHandle(event);
            }
            Err(e)
        }
    }
}

/// Starts a dedicated real-time capture thread against `device_id`,
/// pushing stereo `f32` frames into `producer`. With `exclusive`, negotiates
/// exclusive mode first (falling back to shared mode — see
/// [`initialize_client`]). Whatever format and width the device ended up
/// with is converted at this edge: the first two channels are read, a mono
/// device's one channel goes to both sides.
///
/// All COM setup (see [`setup_capture`]) runs ON the spawned real-time
/// thread, not on the calling thread — the calling thread may be in a
/// different (or no) COM apartment (e.g. Tauri's command dispatch thread,
/// which `tao`'s windowing setup puts into a single-threaded apartment),
/// and WASAPI's COM objects are not safe to create on one thread and use
/// from another. The setup `Result` crosses back to the caller over a
/// bounded channel instead.
pub fn start_capture(
    device_id: &str,
    buffer_size_frames: u32,
    sample_rate: u32,
    exclusive: bool,
    mut producer: HeapProd<StereoFrame>,
    failed: Arc<AtomicBool>,
    overruns: Arc<AtomicU64>,
) -> anyhow::Result<(WasapiCaptureStream, ExclusiveModeResult, LegInfo)> {
    let device_id = device_id.to_string();
    let stop_flag = Arc::new(AtomicBool::new(false));
    let thread_stop = Arc::clone(&stop_flag);
    let (result_tx, result_rx) = mpsc::sync_channel::<anyhow::Result<(ExclusiveModeResult, LegInfo)>>(1);

    let thread = std::thread::spawn(move || {
        ensure_com_initialized();
        let CaptureSetup { client, capture, event, format, channels, result, info } =
            match setup_capture(&device_id, buffer_size_frames, sample_rate, exclusive) {
                Ok(setup) => setup,
                Err(e) => {
                    let _ = result_tx.send(Err(e));
                    return;
                }
            };
        if result_tx.send(Ok((result, info))).is_err() {
            // Caller gave up waiting (e.g. panicked) before we could report
            // success — nothing to serve, tear down and exit.
            unsafe {
                let _ = client.Stop();
                let _ = CloseHandle(event);
            }
            return;
        }

        let frame_bytes = channels as usize * format.bytes();
        let mmcss_once = Once::new();
        let mut device_error: Option<windows::core::Error> = None;
        'outer: while !thread_stop.load(Ordering::Relaxed) {
            // SAFETY: `event` is a valid, still-open event handle for the
            // lifetime of this loop (closed only after the loop exits,
            // below).
            let wait = unsafe { WaitForSingleObject(event, 1000) };
            if wait != WAIT_OBJECT_0 {
                // No period event for 1 s: an unplugged endpoint stops
                // signalling instead of erroring, so probe it — otherwise
                // the loss is never seen and auto-reconnect never runs.
                if let Err(e) = unsafe { client.GetCurrentPadding() } {
                    log::warn!("WASAPI capture device stopped signalling (device may be lost), stopping capture thread: {e}");
                    failed.store(true, Ordering::Release);
                    break 'outer;
                }
                continue;
            }
            mmcss_once.call_once(|| {
                crate::audio::mmcss::boost_current_thread_to_pro_audio();
            });

            // Drain every packet queued since the last wake, not just one —
            // in shared mode especially, more than one packet can arrive
            // between events.
            loop {
                // SAFETY: `capture` is a valid, started `IAudioCaptureClient`.
                let packet_frames = match unsafe { capture.GetNextPacketSize() } {
                    Ok(p) => p,
                    Err(e) => {
                        device_error = Some(e);
                        break;
                    }
                };
                if packet_frames == 0 {
                    break;
                }
                let mut data_ptr = std::ptr::null_mut();
                let mut num_frames = 0u32;
                let mut flags = 0u32;
                // SAFETY: `capture` is valid and started; `data_ptr`/
                // `num_frames`/`flags` are valid out-pointers for this call.
                if let Err(e) = unsafe { capture.GetBuffer(&mut data_ptr, &mut num_frames, &mut flags, None, None) } {
                    device_error = Some(e);
                    break;
                }
                // `GetBuffer` can report success with a null pointer and 0
                // frames (`AUDCLNT_S_BUFFER_EMPTY`, e.g. a muted capture
                // device) — nothing to read, but still must `ReleaseBuffer`
                // the (empty) buffer it handed out before treating this as
                // "drained" and going back to waiting.
                if num_frames == 0 || data_ptr.is_null() {
                    unsafe {
                        let _ = capture.ReleaseBuffer(num_frames);
                    }
                    break;
                }
                // SAFETY: `data_ptr` was just returned by `GetBuffer` above
                // as pointing to `num_frames` frames of `frame_bytes` each
                // (the stream was initialized with `channels` channels of
                // `format`); the slice does not outlive this iteration, and
                // `ReleaseBuffer` below is called before the next `GetBuffer`.
                let data = unsafe { std::slice::from_raw_parts(data_ptr as *const u8, num_frames as usize * frame_bytes) };
                // One ring update per packet; frames that don't fit are
                // dropped (never block the real-time thread) and counted.
                let pushed = if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 {
                    // The buffer's contents are undefined when flagged
                    // silent (e.g. a privacy-muted mic) — push silence.
                    producer.push_iter(std::iter::repeat([0.0, 0.0]).take(num_frames as usize))
                } else {
                    producer.push_iter(read_device_frames(data, format, channels as usize))
                };
                if pushed < num_frames as usize {
                    overruns.fetch_add((num_frames as usize - pushed) as u64, Ordering::Relaxed);
                }
                // SAFETY: releases exactly the `num_frames` `GetBuffer`
                // handed out above, as required before the next
                // `GetBuffer` call.
                unsafe {
                    let _ = capture.ReleaseBuffer(num_frames);
                }
            }
            if let Some(e) = device_error {
                log::warn!("WASAPI capture device error (device may be lost), stopping capture thread: {e}");
                failed.store(true, Ordering::Release);
                break 'outer;
            }
        }
        // SAFETY: `client` was successfully `Start()`ed above; stopping an
        // already-stopped client is also documented as returning `Ok`.
        unsafe {
            let _ = client.Stop();
        }
        // SAFETY: `event` is a valid handle created by this function's
        // `CreateEventW` call above and not used again after this point.
        unsafe {
            let _ = CloseHandle(event);
        }
    });

    match result_rx.recv() {
        Ok(Ok((result, info))) => Ok((WasapiCaptureStream { stop_flag, thread: Some(thread) }, result, info)),
        Ok(Err(e)) => {
            let _ = thread.join();
            Err(e)
        }
        Err(_) => {
            let _ = thread.join();
            Err(anyhow::anyhow!("WASAPI capture setup thread ended without reporting a result"))
        }
    }
}

/// Owns a running WASAPI exclusive/shared-mode render stream's real-time
/// thread and its `IAudioClient`. Signals the thread to stop and joins it
/// on drop; the thread itself stops the client and closes its event handle.
pub struct WasapiRenderStream {
    stop_flag: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for WasapiRenderStream {
    fn drop(&mut self) {
        self.stop_flag.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Everything a render stream needs, produced by [`setup_render`] — see
/// [`setup_capture`]'s doc comment for why this must run on the real-time
/// thread that will go on to use it, not on the calling thread.
struct RenderSetup {
    client: IAudioClient,
    render: IAudioRenderClient,
    event: HANDLE,
    format: SampleFormat,
    channels: u16,
    buffer_frames: u32,
    /// Frames the loop keeps queued in shared mode (see
    /// [`render_queue_frames`]); the whole buffer in exclusive mode.
    queue_frames: u32,
    result: ExclusiveModeResult,
    info: LegInfo,
}

/// Render's counterpart to [`setup_capture`] — same COM-setup shape, same
/// same-thread requirement, plus reading `GetBufferSize()` once the client
/// is initialized (the render loop needs its total buffer size, not just
/// `IAudioRenderClient`).
fn setup_render(device_id: &str, buffer_size_frames: u32, sample_rate: u32, exclusive: bool) -> anyhow::Result<RenderSetup> {
    let device = open_device(device_id)?;
    let Negotiated { client, result, format, channels, period_frames } =
        initialize_client(&device, buffer_size_frames, sample_rate, exclusive)?;

    // SAFETY: see `setup_capture`'s identical `CreateEventW` call.
    let event = unsafe { CreateEventW(None, false, false, None) }?;
    let rest = (|| -> anyhow::Result<(IAudioRenderClient, u32)> {
        // SAFETY: `event` was just created above; `client` has been
        // `Initialize`d above.
        unsafe { client.SetEventHandle(event) }?;
        // SAFETY: requesting `IAudioRenderClient` from an initialized
        // render client is the documented way to obtain it.
        let render: IAudioRenderClient = unsafe { client.GetService() }?;
        // SAFETY: `client` is fully initialized.
        let buffer_frames = unsafe { client.GetBufferSize() }?;
        if result.exclusive {
            // An exclusive event-driven stream starts by playing the buffer
            // as it is, and signals only once that is done: hand it silence.
            // SAFETY: the stream is not started; `SILENT` means the buffer
            // contents are ignored, so nothing is written through the pointer.
            unsafe {
                if render.GetBuffer(buffer_frames).is_ok() {
                    let _ = render.ReleaseBuffer(buffer_frames, AUDCLNT_BUFFERFLAGS_SILENT.0 as u32);
                }
            }
        }
        // SAFETY: `client` is fully initialized and has a service + event
        // handle registered.
        unsafe { client.Start() }?;
        Ok((render, buffer_frames))
    })();

    match rest {
        Ok((render, buffer_frames)) => {
            // What the loop keeps queued is delay: one buffer per period in
            // exclusive mode, `render_queue_frames` in shared mode. A period
            // that cannot be learned leaves the old behaviour: the whole
            // endpoint buffer. SAFETY: `client` is initialized.
            let mut period = 0i64;
            let period_frames = if result.exclusive {
                buffer_frames
            } else if let Some(frames) = period_frames {
                frames
            } else if unsafe { client.GetDevicePeriod(Some(&mut period), None) }.is_ok() && period > 0 {
                ref_time_to_frames(period, sample_rate)
            } else {
                buffer_frames
            };
            let queue_frames = if result.exclusive {
                buffer_frames
            } else {
                render_queue_frames(period_frames, buffer_size_frames, buffer_frames, sample_rate)
            };
            let info = leg_info(period_frames, queue_frames, unsafe { client.GetStreamLatency() }.ok(), sample_rate);
            log::info!("WASAPI render: {}, {period_frames} frames per period, {queue_frames} of {buffer_frames} queued", result.detail);
            Ok(RenderSetup { client, render, event, format, channels, buffer_frames, queue_frames, result, info })
        }
        Err(e) => {
            // SAFETY: `event` was created above by this function and has
            // not been handed to anything else yet on this failure path.
            unsafe {
                let _ = CloseHandle(event);
            }
            Err(e)
        }
    }
}

/// Starts a dedicated real-time render thread against `device_id`, pulling
/// interleaved stereo `f32` samples from `consumer`, running them through
/// the shared mixer stage, and writing the result to the device in whatever
/// format and width it was opened with (see [`initialize_client`]): L/R on
/// the first two channels, their average on a mono device. The ring is read
/// through a [`DriftReader`], which absorbs clock drift against the
/// producer's device.
///
/// See [`start_capture`]'s doc comment for why setup runs on the spawned
/// thread and the result crosses back over a channel rather than being
/// returned directly.
pub fn start_render(
    device_id: &str,
    buffer_size_frames: u32,
    sample_rate: u32,
    exclusive: bool,
    mut consumer: HeapCons<StereoFrame>,
    mixer: MixerState,
    mut virt_producer: Option<HeapProd<StereoFrame>>,
) -> anyhow::Result<(WasapiRenderStream, ExclusiveModeResult, LegInfo)> {
    let device_id = device_id.to_string();
    let stop_flag = Arc::new(AtomicBool::new(false));
    let thread_stop = Arc::clone(&stop_flag);
    let output_is_asio = mixer.output_is_asio;
    let (result_tx, result_rx) = mpsc::sync_channel::<anyhow::Result<(ExclusiveModeResult, LegInfo)>>(1);

    let thread = std::thread::spawn(move || {
        ensure_com_initialized();
        let RenderSetup { client, render, event, format, channels, buffer_frames, queue_frames, result, info } =
            match setup_render(&device_id, buffer_size_frames, sample_rate, exclusive) {
                Ok(setup) => setup,
                Err(e) => {
                    let _ = result_tx.send(Err(e));
                    return;
                }
            };
        let exclusive_stream = result.exclusive;
        if result_tx.send(Ok((result, info))).is_err() {
            unsafe {
                let _ = client.Stop();
                let _ = CloseHandle(event);
            }
            return;
        }

        let frame_bytes = channels as usize * format.bytes();
        let mut reader = DriftReader::new(sample_rate as usize);
        let mut left_buf = vec![0.0f32; buffer_frames as usize];
        let mut right_buf = vec![0.0f32; buffer_frames as usize];
        let mmcss_once = Once::new();
        while !thread_stop.load(Ordering::Relaxed) {
            // SAFETY: `event` is a valid, still-open event handle for the
            // lifetime of this loop.
            let wait = unsafe { WaitForSingleObject(event, 1000) };
            // No event for 1 s: fall through to the `GetCurrentPadding`
            // probe below so an unplugged endpoint (which stops signalling
            // instead of erroring) is detected; a healthy one just has
            // nothing to write.
            if wait == WAIT_OBJECT_0 {
                mmcss_once.call_once(|| {
                    crate::audio::mmcss::boost_current_thread_to_pro_audio();
                });
            }

            // An exclusive event-driven stream takes exactly one whole
            // buffer per event (padding says nothing there), so without an
            // event there is nothing to write — only the loss probe to run.
            let full_buffer = exclusive_stream && wait == WAIT_OBJECT_0;
            let padding = if full_buffer {
                0
            } else {
                // SAFETY: `client` is valid and started.
                match unsafe { client.GetCurrentPadding() } {
                    Ok(p) => p,
                    Err(e) => {
                        log::warn!("WASAPI render device error (device may be lost), stopping render thread: {e}");
                        mixer.stream_failed.store(true, Ordering::Release);
                        break;
                    }
                }
            };
            if exclusive_stream && !full_buffer {
                continue;
            }
            let frames_available = queue_frames.saturating_sub(padding);
            if frames_available == 0 {
                continue;
            }
            let frames = (frames_available as usize).min(left_buf.len());

            // Frames the upstream producer hasn't delivered are silence,
            // counted as underruns.
            read_frames(&mut reader, &mut consumer, &mut left_buf[..frames], &mut right_buf[..frames], &mixer);

            let mixer_result = process_block(&mut left_buf[..frames], &mut right_buf[..frames], &mixer, sample_rate as f64);
            let gate_open = main_output_gate_open(output_is_asio, mixer_result.is_muted, mixer_result.is_loopback);

            if mixer_result.mirror_to_virtual {
                mirror_frames(&mut virt_producer, &left_buf[..frames], &right_buf[..frames], &mixer);
            }

            // SAFETY: `render` is a valid, started `IAudioRenderClient`;
            // `frames_available` was just reported by `GetCurrentPadding`
            // above as the free space in the device's buffer.
            let Ok(data_ptr) = (unsafe { render.GetBuffer(frames_available) }) else {
                continue;
            };
            // `GetBuffer` can in principle report success with a null
            // pointer — guard before building a slice from it, symmetric
            // with the same check on the capture side.
            if data_ptr.is_null() {
                unsafe {
                    let _ = render.ReleaseBuffer(frames_available, 0);
                }
                continue;
            }
            // SAFETY: `data_ptr` was just returned by `GetBuffer` above as
            // pointing to `frames_available` writable frames of
            // `frame_bytes` each (the stream was initialized with `channels`
            // channels of `format`); the slice does not outlive this
            // iteration, and `ReleaseBuffer` below is called before the next
            // `GetBuffer`.
            let out = unsafe { std::slice::from_raw_parts_mut(data_ptr, frames_available as usize * frame_bytes) };
            write_device_frames(out, format, channels as usize, &left_buf[..frames], &right_buf[..frames], gate_open);
            // SAFETY: releases exactly the `frames_available` `GetBuffer`
            // handed out above, as required before the next `GetBuffer`
            // call.
            unsafe {
                let _ = render.ReleaseBuffer(frames_available, 0);
            }
        }
        // SAFETY: `client` was successfully `Start()`ed above.
        unsafe {
            let _ = client.Stop();
        }
        // SAFETY: `event` is a valid handle created by this function's
        // `CreateEventW` call above and not used again after this point.
        unsafe {
            let _ = CloseHandle(event);
        }
    });

    match result_rx.recv() {
        Ok(Ok((result, info))) => Ok((WasapiRenderStream { stop_flag, thread: Some(thread) }, result, info)),
        Ok(Err(e)) => {
            let _ = thread.join();
            Err(e)
        }
        Err(_) => {
            let _ = thread.join();
            Err(anyhow::anyhow!("WASAPI render setup thread ended without reporting a result"))
        }
    }
}

// ---------------------------------------------------------------------
// Endpoint change notifications
// ---------------------------------------------------------------------

/// Set by Windows when audio endpoints change; read (and cleared) by
/// `AudioManager::housekeeping`.
#[derive(Default)]
pub struct DeviceEvents {
    /// An endpoint was added, removed, or changed state — or the default moved.
    pub changed: AtomicBool,
    /// The default (console) capture or render endpoint changed.
    pub default_changed: AtomicBool,
}

/// The `IMMNotificationClient` Windows calls. A hand-laid-out COM object
/// (vtable pointer first, then a reference count): `windows`' `#[implement]`
/// macro would write this, but it needs `windows-core` as a direct
/// dependency of this crate.
///
/// The callbacks run on a system thread, inside the audio service's
/// notification dispatch: they must not block or call back into the device
/// APIs. Two atomic stores and an unpark, nothing else — every decision is
/// taken by the thread they wake.
#[repr(C)]
struct Notifier {
    vtbl: &'static IMMNotificationClient_Vtbl,
    refs: AtomicU32,
    events: Arc<DeviceEvents>,
    wake: std::thread::Thread,
}

static NOTIFIER_VTBL: IMMNotificationClient_Vtbl = IMMNotificationClient_Vtbl {
    base__: windows::core::IUnknown_Vtbl {
        QueryInterface: Notifier::query_interface,
        AddRef: Notifier::add_ref,
        Release: Notifier::release,
    },
    OnDeviceStateChanged: Notifier::on_state_changed,
    OnDeviceAdded: Notifier::on_added_or_removed,
    OnDeviceRemoved: Notifier::on_added_or_removed,
    OnDefaultDeviceChanged: Notifier::on_default_changed,
    OnPropertyValueChanged: Notifier::on_property_changed,
};

// SAFETY (all methods): COM passes `this` as the interface pointer handed
// out by `Notifier::create`, i.e. a pointer to a live `Notifier` — alive for
// as long as its reference count is above zero.
impl Notifier {
    fn create(events: Arc<DeviceEvents>, wake: std::thread::Thread) -> IMMNotificationClient {
        let raw = Box::into_raw(Box::new(Notifier { vtbl: &NOTIFIER_VTBL, refs: AtomicU32::new(1), events, wake }));
        // SAFETY: `raw` starts with a pointer to an `IMMNotificationClient`
        // vtable and carries the one reference the wrapper now owns.
        unsafe { IMMNotificationClient::from_raw(raw as *mut c_void) }
    }

    fn signal(this: *mut c_void, default_changed: bool) -> HRESULT {
        // SAFETY: see the impl-level note.
        let this = unsafe { &*(this as *const Notifier) };
        if default_changed {
            this.events.default_changed.store(true, Ordering::Release);
        }
        this.events.changed.store(true, Ordering::Release);
        this.wake.unpark();
        S_OK
    }

    unsafe extern "system" fn query_interface(this: *mut c_void, iid: *const GUID, out: *mut *mut c_void) -> HRESULT {
        if iid.is_null() || out.is_null() {
            return E_POINTER;
        }
        // SAFETY: both pointers were just checked; COM guarantees they are valid.
        unsafe {
            if *iid == IMMNotificationClient::IID || *iid == windows::core::IUnknown::IID {
                Self::add_ref(this);
                *out = this;
                S_OK
            } else {
                *out = std::ptr::null_mut();
                E_NOINTERFACE
            }
        }
    }

    unsafe extern "system" fn add_ref(this: *mut c_void) -> u32 {
        // SAFETY: see the impl-level note.
        unsafe { &*(this as *const Notifier) }.refs.fetch_add(1, Ordering::Relaxed) + 1
    }

    unsafe extern "system" fn release(this: *mut c_void) -> u32 {
        // SAFETY: see the impl-level note; the last reference frees the box
        // `create` leaked, and nothing touches `this` afterwards.
        let left = unsafe { &*(this as *const Notifier) }.refs.fetch_sub(1, Ordering::AcqRel) - 1;
        if left == 0 {
            drop(unsafe { Box::from_raw(this as *mut Notifier) });
        }
        left
    }

    unsafe extern "system" fn on_state_changed(this: *mut c_void, _id: PCWSTR, _state: DEVICE_STATE) -> HRESULT {
        Self::signal(this, false)
    }

    unsafe extern "system" fn on_added_or_removed(this: *mut c_void, _id: PCWSTR) -> HRESULT {
        Self::signal(this, false)
    }

    unsafe extern "system" fn on_default_changed(this: *mut c_void, _flow: EDataFlow, role: ERole, _id: PCWSTR) -> HRESULT {
        // One change is reported once per role; `eConsole` is the role
        // `list_wasapi_devices` resolves "default" with.
        if role == eConsole {
            Self::signal(this, true)
        } else {
            S_OK
        }
    }

    unsafe extern "system" fn on_property_changed(_this: *mut c_void, _id: PCWSTR, _key: PROPERTYKEY) -> HRESULT {
        S_OK
    }
}

/// A live endpoint-notification registration; unregisters on drop. Not
/// `Send`: it stays on the thread that created it.
pub struct DeviceWatch {
    enumerator: IMMDeviceEnumerator,
    client: IMMNotificationClient,
}

impl Drop for DeviceWatch {
    fn drop(&mut self) {
        // SAFETY: `client` is the callback registered on `enumerator` below.
        unsafe {
            let _ = self.enumerator.UnregisterEndpointNotificationCallback(&self.client);
        }
    }
}

/// Has Windows set `events` and unpark `wake` whenever an audio endpoint is
/// added, removed, changes state, or the default changes. `None` if the
/// registration fails: callers then simply keep polling as before.
pub fn watch_devices(events: Arc<DeviceEvents>, wake: std::thread::Thread) -> Option<DeviceWatch> {
    ensure_com_initialized();
    // SAFETY: standard enumerator creation, as in `list_wasapi_devices`.
    let enumerator: IMMDeviceEnumerator = unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }.ok()?;
    let client = Notifier::create(events, wake);
    // SAFETY: `client` is a valid COM object, kept alive (and unregistered)
    // by the returned `DeviceWatch`.
    unsafe { enumerator.RegisterEndpointNotificationCallback(&client) }.ok()?;
    Some(DeviceWatch { enumerator, client })
}

#[cfg(test)]
mod notifier_tests {
    use super::*;
    use windows::Win32::Media::Audio::{eCommunications, eRender as render_flow};

    /// Drives the hand-laid-out COM object through the real interface
    /// wrapper, the way Windows calls it: proves the vtable order, the
    /// reference counting and what each callback flags.
    #[test]
    fn each_callback_flags_the_right_thing_and_the_object_frees_itself() {
        let events = Arc::new(DeviceEvents::default());
        let client = Notifier::create(Arc::clone(&events), std::thread::current());
        let take = |flag: &AtomicBool| flag.swap(false, Ordering::Relaxed);
        let id = windows::core::w!("endpoint");
        // SAFETY: `client` is a live `IMMNotificationClient`.
        unsafe {
            client.OnDeviceAdded(id).unwrap();
            assert!(take(&events.changed) && !take(&events.default_changed));
            client.OnDeviceRemoved(id).unwrap();
            assert!(take(&events.changed) && !take(&events.default_changed));
            client.OnDeviceStateChanged(id, DEVICE_STATE_ACTIVE).unwrap();
            assert!(take(&events.changed) && !take(&events.default_changed));
            client.OnDefaultDeviceChanged(render_flow, eCommunications, id).unwrap();
            assert!(!take(&events.changed) && !take(&events.default_changed), "only the console role counts");
            client.OnDefaultDeviceChanged(render_flow, eConsole, id).unwrap();
            assert!(take(&events.changed) && take(&events.default_changed));
            client.OnPropertyValueChanged(id, PROPERTYKEY::default()).unwrap();
            assert!(!take(&events.changed), "property changes are ignored");
        }
        // The unpark above left this thread's token set: the wake arrived.
        let t0 = std::time::Instant::now();
        std::thread::park_timeout(std::time::Duration::from_secs(5));
        assert!(t0.elapsed() < std::time::Duration::from_secs(4), "housekeeping thread was woken");

        // QueryInterface hands out the same object, counted; the last
        // release frees it (and its hold on `events`).
        let unknown: windows::core::IUnknown = client.cast().unwrap();
        let again: IMMNotificationClient = unknown.cast().unwrap();
        assert!(client.cast::<IMMDeviceEnumerator>().is_err(), "E_NOINTERFACE for anything else");
        assert_eq!(Arc::strong_count(&events), 2);
        drop((client, unknown));
        assert_eq!(Arc::strong_count(&events), 2, "still referenced");
        drop(again);
        assert_eq!(Arc::strong_count(&events), 1, "freed with the last reference");
    }
}

#[cfg(test)]
mod exclusive_tests {
    use super::*;

    #[test]
    fn aligns_period_up_to_the_next_multiple_when_not_aligned() {
        // REFERENCE_TIME units are 100ns; GetBufferSize reports frames.
        // 47 frames not aligned to a driver's 48-frame block -> round up to 48.
        assert_eq!(align_frames_up(47, 48), 48);
        assert_eq!(align_frames_up(96, 48), 96);
        assert_eq!(align_frames_up(1, 48), 48);
    }

    #[test]
    fn leg_latency_is_the_buffer_plus_what_the_device_reports() {
        assert_eq!(ref_time_to_frames(100_000, 48_000), 480);
        assert_eq!(ref_time_to_frames(-5, 48_000), 0);
        assert_eq!(leg_info(480, 480, None, 48_000), LegInfo { buffer_frames: 480, latency_frames: 480 });
        assert_eq!(leg_info(480, 1056, Some(100_000), 48_000), LegInfo { buffer_frames: 480, latency_frames: 1536 });
    }

    #[test]
    fn a_shared_render_loop_queues_a_period_and_a_margin_or_what_the_user_asked() {
        // 10 ms engine period, 22 ms endpoint buffer, 48 kHz.
        assert_eq!(render_queue_frames(480, 128, 1056, 48_000), 720, "one period + half a period");
        assert_eq!(render_queue_frames(480, 1024, 1056, 48_000), 1024, "a large requested buffer is kept");
        assert_eq!(render_queue_frames(480, 4096, 1056, 48_000), 1056, "never more than the endpoint holds");
        // IAudioClient3 at 128 frames: the margin has a 2 ms floor.
        assert_eq!(render_queue_frames(128, 64, 1056, 48_000), 224);
        assert_eq!(render_queue_frames(1056, 64, 1056, 48_000), 1056, "period unknown: the whole buffer, as before");
    }

    #[test]
    fn the_low_latency_period_needs_the_untouched_mix_format_and_a_real_gain() {
        let mix = MixInfo { rate: 48_000, channels: 2, channel_mask: 3, float32: true };
        assert_eq!(low_latency_period(mix, 48_000, 480, 128), Some(128));
        assert_eq!(low_latency_period(mix, 48_000, 480, 480), None, "driver offers nothing below the default");
        assert_eq!(low_latency_period(mix, 44_100, 480, 128), None, "needs rate conversion: ordinary shared path");
        assert_eq!(low_latency_period(MixInfo { float32: false, ..mix }, 48_000, 480, 128), None);
        assert_eq!(low_latency_period(mix, 48_000, 480, 0), None);
    }

    #[test]
    fn exclusive_formats_are_offered_best_first_and_at_the_device_width_last() {
        use SampleFormat::*;
        let stereo = exclusive_candidates(2, 3);
        assert_eq!(stereo.iter().map(|f| f.sample).collect::<Vec<_>>(), [F32, I24In32, I24, I16]);
        assert!(stereo.iter().all(|f| f.channels == 2 && f.channel_mask == 3));
        let mono = exclusive_candidates(1, 0);
        assert!(mono.iter().all(|f| f.channels == 1 && f.channel_mask == 4), "front centre");
        // A 7.1 interface: stereo first, then all eight with its own mask.
        let wide = exclusive_candidates(8, 0x63F);
        assert_eq!(wide.len(), 8);
        assert_eq!((wide[0].sample, wide[0].channels, wide[0].channel_mask), (F32, 2, 3));
        assert_eq!((wide[1].sample, wide[1].channels, wide[1].channel_mask), (F32, 8, 0x63F));
        assert_eq!((wide[7].sample, wide[7].channels), (I16, 8));
        assert_eq!(channel_mask_for(6, 0), 0x3F, "no usable device mask: the first six speakers");
    }

    #[test]
    fn extensible_formats_carry_container_valid_bits_and_subformat() {
        let fmt = |sample| extensible_format(48_000, DeviceFormat { sample, channels: 2, channel_mask: 3 });
        for (sample, container, valid, align, float) in [
            (SampleFormat::F32, 32, 32, 8, true),
            (SampleFormat::I24In32, 32, 24, 8, false),
            (SampleFormat::I24, 24, 24, 6, false),
            (SampleFormat::I16, 16, 16, 4, false),
        ] {
            let f = fmt(sample);
            let (inner, sub, mask) = (f.Format, f.SubFormat, f.dwChannelMask);
            let (tag, bits, block, bytes_per_sec, extra) = (inner.wFormatTag, inner.wBitsPerSample, inner.nBlockAlign, inner.nAvgBytesPerSec, inner.cbSize);
            assert_eq!((tag, extra, mask), (0xFFFE, 22, 3), "{sample:?}");
            assert_eq!((bits, block, bytes_per_sec), (container, align, 48_000 * align as u32), "{sample:?}");
            // SAFETY: plain-data union, written as `wValidBitsPerSample`.
            assert_eq!(unsafe { f.Samples.wValidBitsPerSample }, valid, "{sample:?}");
            assert_eq!(sub == SUBTYPE_IEEE_FLOAT, float, "{sample:?}");
            assert_eq!(sub == SUBTYPE_PCM, !float, "{sample:?}");
        }
    }

    #[test]
    fn a_mix_format_is_read_whether_plain_or_extensible() {
        let ext = extensible_format(44_100, DeviceFormat { sample: SampleFormat::F32, channels: 6, channel_mask: 0x3F });
        // SAFETY: both pointers are to complete, live format structs.
        unsafe {
            assert_eq!(
                read_mix_info(&ext as *const _ as *const WAVEFORMATEX),
                MixInfo { rate: 44_100, channels: 6, channel_mask: 0x3F, float32: true }
            );
            let pcm = extensible_format(48_000, DeviceFormat { sample: SampleFormat::I16, channels: 2, channel_mask: 3 });
            assert!(!read_mix_info(&pcm as *const _ as *const WAVEFORMATEX).float32);
            let plain = wave_format_for_channels(48_000, 1);
            assert_eq!(read_mix_info(&plain), MixInfo { rate: 48_000, channels: 1, channel_mask: 0, float32: true });
        }
    }

    #[test]
    fn frames_to_reference_time_matches_sample_rate() {
        // 480 frames @ 48kHz = 10ms = 100_000 * 100ns units.
        assert_eq!(frames_to_ref_time(480, 48_000), 100_000);
    }
}
