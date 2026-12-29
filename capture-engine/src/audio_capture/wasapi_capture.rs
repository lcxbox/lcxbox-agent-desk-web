use std::ptr::null_mut;

use crate::{
    error::CaptureError,
    model::audio_capture::{AudioBuffer, AudioCapture, AudioDeviceEnumerator, WaveFormat},
};
use desk_signal_facade::model::{
    audio_capture::{AudioDataFlow, AudioDevice, SelectedAudioDevice},
    desk_settings::DeskSettings,
};
use desk_utils::error::DeskErrorCode;
use windows::Win32::{
    Devices::FunctionDiscovery::PKEY_Device_FriendlyName,
    Media::{
        Audio::{
            AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_E_DEVICE_INVALIDATED, AUDCLNT_SHAREMODE_SHARED,
            AUDCLNT_STREAMFLAGS_LOOPBACK, DEVICE_STATE_ACTIVE, IAudioCaptureClient, IAudioClient,
            IMMDevice, IMMDeviceEnumerator, IMMEndpoint, MMDeviceEnumerator, WAVE_FORMAT_PCM,
            WAVEFORMATEX, WAVEFORMATEXTENSIBLE, WAVEFORMATEXTENSIBLE_0, eAll, eCapture, eConsole,
            eRender,
        },
        KernelStreaming::WAVE_FORMAT_EXTENSIBLE,
        Multimedia::KSDATAFORMAT_SUBTYPE_IEEE_FLOAT,
    },
    System::Com::{
        CLSCTX_ALL, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
        CoUninitialize, STGM_READ,
    },
};
use windows_core::{GUID, Interface};

/// REFERENCE_TIME time units per second and per millisecond
const REFTIMES_PER_SEC: u64 = 10000000;
pub const REFTIMES_PER_MILLISEC: u64 = REFTIMES_PER_SEC / 1000;

/// Tracks whether this thread acquired a COM apartment reference that must be
/// paired with `CoUninitialize` on drop (`RPC_E_CHANGED_MODE` must not uninit).
struct ComApartmentGuard {
    owned: bool,
}

impl ComApartmentGuard {
    fn init_sta() -> Result<Self, CaptureError> {
        use windows::Win32::Foundation::{RPC_E_CHANGED_MODE, S_FALSE, S_OK};
        let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        if hr == S_OK || hr == S_FALSE {
            Ok(Self { owned: true })
        } else if hr == RPC_E_CHANGED_MODE {
            Ok(Self { owned: false })
        } else {
            hr.ok()?;
            Ok(Self { owned: false })
        }
    }
}

impl Drop for ComApartmentGuard {
    fn drop(&mut self) {
        if self.owned {
            log::info!("dropping thread, uninitializing COM");
            unsafe { CoUninitialize() };
        }
    }
}

pub fn init_thread() -> Result<(), CaptureError> {
    let guard = ComApartmentGuard::init_sta()?;
    // Manual `init_thread`/`destroy_thread` callers manage COM teardown
    // explicitly, so do not uninitialize before returning.
    std::mem::forget(guard);
    Ok(())
}

pub fn destroy_thread() -> Result<(), CaptureError> {
    log::info!("dropping thread, uninitializing COM");
    unsafe { CoUninitialize() };
    Ok(())
}

pub struct WasapiAudioCapture {
    pub format: WAVEFORMATEXTENSIBLE,
    pub audio_client: IAudioClient,
    pub audio_capture_client: IAudioCaptureClient,
    pub hns_actual_duration: u64,
    /// Indicates if the audio capture has started
    /// This is used to prevent starting the capture multiple times
    pub started: bool,
    _com_guard: ComApartmentGuard,
}

#[derive(Debug)]
pub struct WasapiAudioBuffer {
    pub buffer: Vec<u8>,   // Raw audio data
    pub num_frames: usize, // Number of frames
}

impl AudioBuffer for WasapiAudioBuffer {
    fn get_buffer_slice(&self) -> &[u8] {
        self.buffer.as_slice()
    }

    fn get_num_frames(&self) -> usize {
        self.num_frames
    }
}

impl From<WAVEFORMATEX> for WaveFormat {
    fn from(format: WAVEFORMATEX) -> Self {
        WaveFormat {
            format_tag: format.wFormatTag,
            channels: format.nChannels,
            samples_per_sec: format.nSamplesPerSec,
            avg_bytes_per_sec: format.nAvgBytesPerSec,
            block_align: format.nBlockAlign,
            bits_per_sample: format.wBitsPerSample,
        }
    }
}

fn log_wave_format(format: &WAVEFORMATEXTENSIBLE) {
    let mut log_str = format!(
        "Audio format: cbSize={}, nAvgBytesPerSec={}, nBlockAlign={}, nChannels={}, nSamplesPerSec={}, wBitsPerSample={}, wFormatTag={}",
        { format.Format.cbSize },
        { format.Format.nAvgBytesPerSec },
        { format.Format.nBlockAlign },
        { format.Format.nChannels },
        { format.Format.nSamplesPerSec },
        { format.Format.wBitsPerSample },
        { format.Format.wFormatTag }
    );
    if format.Format.wFormatTag == WAVE_FORMAT_EXTENSIBLE as u16 {
        let dw_channel_mask = format.dwChannelMask;
        let sub_format = format.SubFormat;
        let valid_bits_pre_sample = unsafe { format.Samples.wValidBitsPerSample };
        let sample_pre_block = unsafe { format.Samples.wSamplesPerBlock };
        log_str+= format!(
                "\nAudio extensible format: SubFormat={:?}, dwChannelMask={}, wValidBitsPerSample={}, wSamplesPerBlock={}",
                sub_format,
                dw_channel_mask,
                valid_bits_pre_sample,
                sample_pre_block
            ).as_str();
        if sub_format == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT {
            log_str += "\nAudio format is IEEE_FLOAT";
        }
    }
    log::info!("{}", log_str);
}

pub struct WasapiAudioDeviceEnumerator {
    _com_guard: ComApartmentGuard,
}

impl WasapiAudioDeviceEnumerator {
    pub fn new() -> Result<Self, CaptureError> {
        let com_guard = ComApartmentGuard::init_sta()?;
        Ok(Self {
            _com_guard: com_guard,
        })
    }
}

impl AudioDeviceEnumerator for WasapiAudioDeviceEnumerator {
    fn get_device_list(&self) -> Result<Vec<AudioDevice>, CaptureError> {
        let device_enumerator: IMMDeviceEnumerator =
            unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)? };

        // get default audio endpoint for render and capture
        let result = unsafe { device_enumerator.GetDefaultAudioEndpoint(eRender, eConsole) };
        let default_render_device_id = match result {
            Ok(device) => {
                let device_id = WasapiAudioCapture::get_device_id(&device)?;
                log::info!("Default render audio endpoint: {}", device_id);
                Some(device_id)
            }
            Err(error) => {
                log::warn!("Failed to get default render audio endpoint: {}", error);
                None
            }
        };

        let result = unsafe { device_enumerator.GetDefaultAudioEndpoint(eCapture, eConsole) };
        let default_capture_device_id = match result {
            Ok(device) => {
                let device_id = WasapiAudioCapture::get_device_id(&device)?;
                log::info!("Default capture audio endpoint: {:?}", device_id);
                Some(device_id)
            }
            Err(error) => {
                log::warn!("Failed to get default capture audio endpoint: {}", error);
                None
            }
        };
        let collection =
            unsafe { device_enumerator.EnumAudioEndpoints(eAll, DEVICE_STATE_ACTIVE)? };
        let count = unsafe { collection.GetCount()? };
        let mut devices = Vec::with_capacity(count as usize);
        for i in 0..count {
            let device = unsafe { collection.Item(i) }?;
            let device_id = WasapiAudioCapture::get_device_id(&device)?;
            let prop_store = unsafe { device.OpenPropertyStore(STGM_READ) }?;

            let prop_var = unsafe { prop_store.GetValue(&PKEY_Device_FriendlyName) }?;
            let firendly_name = if !prop_var.is_empty() {
                let firendly_name_ptr = unsafe { prop_var.Anonymous.Anonymous.Anonymous.pwszVal };
                unsafe { firendly_name_ptr.to_string()? }
            } else {
                "".to_string()
            };
            let endpoint = device.cast::<IMMEndpoint>()?;
            let data_flow = unsafe { endpoint.GetDataFlow() }?;
            log::info!(
                "index: {}, device_id: {}, firendly_name: {}, data flow: {:?}",
                i,
                device_id,
                firendly_name,
                data_flow
            );
            let audio_data_flow;
            let default_device;

            if data_flow == eCapture {
                audio_data_flow = AudioDataFlow::Capture;
                default_device = default_capture_device_id
                    .as_ref()
                    .is_some_and(|d| *d == device_id);
            } else if data_flow == eRender {
                audio_data_flow = AudioDataFlow::Render;
                default_device = default_render_device_id
                    .as_ref()
                    .is_some_and(|d| *d == device_id);
            } else {
                panic!("Should not be happend")
            }
            devices.push(AudioDevice {
                id: device_id,
                firendly_name,
                data_flow: audio_data_flow,
                default: default_device,
            });
        }
        Ok(devices)
    }
}

impl Drop for WasapiAudioDeviceEnumerator {
    fn drop(&mut self) {
        log::info!("WasapiAudioDeviceEnumerator dropped");
    }
}

impl AudioCapture for WasapiAudioCapture {
    fn get_buffer(&self) -> Result<Box<dyn AudioBuffer + Send + Sync>, CaptureError> {
        let mut buffer = vec![];
        let mut num_frames: usize = 0;
        loop {
            let result = self.get_one_buffer();
            if let Err(error) = result {
                if let CaptureError::WindowsResultError(ref _backtrace, ref windows_error) = error
                    && windows_error.code() == AUDCLNT_E_DEVICE_INVALIDATED
                {
                    log::warn!("audio device is invalidated");
                    return CaptureError::custom_error(
                        DeskErrorCode::ACTION_NEED_RETRY,
                        "Audio device is invalidated, please retry",
                    );
                }
                return Err(error);
            }
            let one_buffer = result?;
            if one_buffer.buffer.is_empty() {
                break;
            }
            let one_buffer_len = one_buffer.buffer.len();

            buffer.extend(one_buffer.buffer);
            num_frames += one_buffer.num_frames;

            log::trace!(
                "add {} frames, buffer size: {} bytes, total {} frames, total buffer size: {} bytes",
                one_buffer.num_frames,
                one_buffer_len,
                num_frames,
                buffer.len(),
            );
        }
        Ok(Box::new(WasapiAudioBuffer { buffer, num_frames }))
    }

    fn start(&mut self) -> Result<WaveFormat, CaptureError> {
        if self.started {
            log::warn!("Audio capture has already started, ignoring start request.");
            return Ok(self.format.Format.into());
        }
        log::info!("Start to record audio...");
        unsafe { self.audio_client.Start() }?;
        log::info!("Audio recording started.");
        self.started = true;
        Ok(self.format.Format.into())
    }

    fn stop(&mut self) -> Result<(), CaptureError> {
        if !self.started {
            log::warn!("Audio capture has not started, ignoring stop request.");
            return Ok(());
        }
        log::info!("stopping wasapi audio capture client");
        unsafe {
            self.audio_client.Stop()?;
        }
        log::info!("Wasapi audio capture client stopped");
        self.started = false;
        Ok(())
    }
}

impl Drop for WasapiAudioCapture {
    fn drop(&mut self) {
        log::info!("Dropping WasapiAudioCapture, stopping audio client");
        if self.started {
            let _ = self.stop();
        }
        log::info!("WasapiAudioCapture dropped");
    }
}

impl WasapiAudioCapture {
    pub fn get_device_id(device: &IMMDevice) -> Result<String, CaptureError> {
        let device_id_ptr = unsafe { device.GetId() }?;
        let device_id = unsafe { device_id_ptr.to_string() }?;
        unsafe { CoTaskMemFree(Some(device_id_ptr.as_ptr() as *const _)) };
        Ok(device_id)
    }

    /// Create a new instance of AudioRecord. Initializes COM
    /// see https://learn.microsoft.com/zh-cn/windows/win32/coreaudio/capturing-a-stream
    #[allow(unreachable_patterns)]
    pub fn new(desk_settings: &DeskSettings) -> Result<Self, CaptureError> {
        let com_guard = ComApartmentGuard::init_sta()?;

        let audio_device = if let Some(ref device) = desk_settings.audio_device {
            device.clone()
        } else {
            SelectedAudioDevice::default()
        };
        let device_enumerator: IMMDeviceEnumerator =
            unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)? };
        let dataflow = match audio_device.audio_data_flow {
            AudioDataFlow::Render => eRender,
            AudioDataFlow::Capture => eCapture,
            _ => {
                return CaptureError::custom_error(
                    DeskErrorCode::SYSTEM_ERROR,
                    &format!(
                        "Unknown audio data flow: {:?}",
                        audio_device.audio_data_flow
                    ),
                );
            }
        };
        let device = unsafe {
            if let Some(device_id) = audio_device.audio_device_id {
                let raw_device_id = format!("{}\0", device_id)
                    .encode_utf16()
                    .collect::<Vec<u16>>();
                device_enumerator
                    .GetDevice(windows::core::PCWSTR::from_raw(raw_device_id.as_ptr()))?
            } else {
                device_enumerator.GetDefaultAudioEndpoint(dataflow, eConsole)?
            }
        };

        let audio_client: IAudioClient = unsafe { device.Activate(CLSCTX_ALL, None) }?;
        let p_mix_format = unsafe { audio_client.GetMixFormat()? };
        let pformat = p_mix_format;
        let format = WasapiAudioCapture::get_wave_format_tensible(p_mix_format);
        log_wave_format(&format);

        let pcm_format = WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_PCM as u16,
            nChannels: 2,
            nSamplesPerSec: 48000,
            nAvgBytesPerSec: 48000 * 4,
            nBlockAlign: 4,
            wBitsPerSample: 16,
            cbSize: 0,
        };
        let mut closet_format_match: *mut WAVEFORMATEX = null_mut();
        let result = unsafe {
            audio_client.IsFormatSupported(
                AUDCLNT_SHAREMODE_SHARED,
                &pcm_format,
                Some(&mut closet_format_match),
            )
        };
        if result.is_ok() {
            log::info!("Support pcm!");
            //pformat = &mut pcm_format;
        } else {
            log::info!("not support pcm");
        }
        if let Some(closet_format) = unsafe { closet_format_match.as_mut() } {
            let format = WasapiAudioCapture::get_wave_format_tensible(closet_format);
            log_wave_format(&format);
        }
        // see https://learn.microsoft.com/zh-cn/windows/win32/coreaudio/loopback-recording
        let streamflags = if dataflow == eRender {
            AUDCLNT_STREAMFLAGS_LOOPBACK
        } else {
            0
        };
        unsafe { CoTaskMemFree(Some(closet_format_match as *mut _)) };
        unsafe {
            audio_client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                streamflags,
                REFTIMES_PER_SEC as i64,
                0,
                pformat,
                None,
            )?
        };
        unsafe { CoTaskMemFree(Some(p_mix_format as *mut _)) };
        let buffer_frame_count = unsafe { audio_client.GetBufferSize() }?;

        let hns_actual_duration =
            REFTIMES_PER_SEC * buffer_frame_count as u64 / format.Format.nSamplesPerSec as u64;

        let audio_capture_client: IAudioCaptureClient = unsafe { audio_client.GetService() }?;
        Ok(WasapiAudioCapture {
            format,
            audio_client,
            audio_capture_client,
            hns_actual_duration,
            started: false,
            _com_guard: com_guard,
        })
    }

    fn get_wave_format_tensible(format: *mut WAVEFORMATEX) -> WAVEFORMATEXTENSIBLE {
        let tmp_format = unsafe { *format };
        if tmp_format.wFormatTag == WAVE_FORMAT_EXTENSIBLE as u16 {
            let p_wave_format_extensible = format as *mut WAVEFORMATEXTENSIBLE;
            return unsafe { *p_wave_format_extensible };
        }
        WAVEFORMATEXTENSIBLE {
            Format: tmp_format,
            Samples: WAVEFORMATEXTENSIBLE_0 { wReserved: 0 },
            dwChannelMask: 0,
            SubFormat: GUID::default(),
        }
    }

    pub fn get_buffer_size(&self) -> Result<u32, CaptureError> {
        let packet_size = unsafe { self.audio_capture_client.GetNextPacketSize() }?;
        Ok(packet_size)
    }

    pub fn get_one_buffer(&self) -> Result<WasapiAudioBuffer, CaptureError> {
        let mut pdata: *mut u8 = std::ptr::null_mut();
        let mut numframestoread: u32 = 0;
        let mut dwflags: u32 = 0;

        unsafe {
            self.audio_capture_client.GetBuffer(
                &mut pdata,
                &mut numframestoread,
                &mut dwflags,
                None,
                None,
            )?
        };
        log::trace!(
            "dwflags: {}, buffer pointer: {:#x}, frame number: {}",
            dwflags,
            pdata as usize,
            numframestoread
        );

        let pdata_len: usize = numframestoread as usize * self.format.Format.nBlockAlign as usize; // Calculate the length of the buffer in bytes

        let buffer_vec = if pdata.is_null() || numframestoread == 0 {
            vec![]
        } else if dwflags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 {
            vec![0; pdata_len]
        } else {
            let buffer = unsafe { std::slice::from_raw_parts(pdata, pdata_len) };
            buffer.to_vec()
        };

        unsafe {
            self.audio_capture_client.ReleaseBuffer(numframestoread)?;
        }
        Ok(WasapiAudioBuffer {
            buffer: buffer_vec,
            num_frames: numframestoread as usize,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::{sync::Once, thread::sleep, time};

    use desk_utils::logs::init_logs;
    use log::LevelFilter;

    use super::*;

    static INIT: Once = Once::new();
    pub fn initialize() {
        INIT.call_once(|| {
            // initialization code here
            let _ = init_logs(LevelFilter::Debug);
            init_thread().unwrap();
        });
    }

    #[test]
    fn test_device_info() -> Result<(), CaptureError> {
        initialize();
        let capture = WasapiAudioDeviceEnumerator::new()?;
        let devices = capture.get_device_list()?;
        log::debug!("all devices: {:?}", devices);
        Ok(())
    }

    // Disabled by default: requires a working default audio render
    // device (returns HRESULT 0x80070490 "Element not found" on hosts
    // with no audio hardware, e.g. headless CI). Re-enable with
    // `cargo test -- --ignored` when validating audio capture manually.
    #[test]
    #[ignore]
    fn test_write_wav() -> Result<(), CaptureError> {
        initialize();
        let desk_settings = DeskSettings::default();
        let mut audio_record = WasapiAudioCapture::new(&desk_settings)?;
        audio_record.start()?;

        let spec = hound::WavSpec {
            channels: 2,
            sample_rate: 48000,
            bits_per_sample: 32,
            sample_format: hound::SampleFormat::Float,
        };
        let mut writer = hound::WavWriter::create("sample/sine.wav", spec).unwrap();
        let dur = time::Duration::from_millis(
            audio_record.hns_actual_duration / REFTIMES_PER_MILLISEC / 2,
        );
        log::info!("sleep for {:?} every time", dur);
        for i in 0..30 {
            sleep(dur);
            let buffer = audio_record.get_buffer()?;
            let slice = buffer.get_f32_buffer_slice();
            log::info!("buffer{} len: {}", i, slice.len());
            for sample in slice {
                writer.write_sample(*sample).unwrap();
            }
        }
        audio_record.stop()?;
        Ok(())
    }
}
