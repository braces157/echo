//! The microphone, opened straight through Windows.

use crate::audio::TARGET_SAMPLE_RATE;
use std::ptr;
use windows::core::{Interface, Owned, Result, HRESULT, PCWSTR};
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Foundation::{E_ACCESSDENIED, ERROR_NOT_FOUND, HANDLE};
use windows::Win32::Media::Audio::{
    eCapture, eConsole, AudioCategory_Speech, AudioClientProperties, IAudioCaptureClient,
    IAudioClient, IAudioClient2, IMMDevice, IMMDeviceEnumerator, MMDeviceEnumerator,
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_E_DEVICE_INVALIDATED, AUDCLNT_E_DEVICE_IN_USE,
    AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
    AUDCLNT_STREAMFLAGS_EVENTCALLBACK, AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
    AUDCLNT_STREAMOPTIONS_NONE, DEVICE_STATE_ACTIVE, WAVEFORMATEX,
};
use windows::Win32::System::Com::StructuredStorage::{PropVariantClear, PropVariantToStringAlloc};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL,
    COINIT_APARTMENTTHREADED, COINIT_MULTITHREADED, STGM_READ,
};
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};

/// How many of the units Windows measures sound in make a second.
pub const SECOND: u64 = 10_000_000;

/// The time by the clock that recorded sound is stamped with.
pub fn now() -> u64 {
    let (mut ticks, mut per_second) = (0i64, 1i64);
    unsafe {
        let _ = QueryPerformanceCounter(&mut ticks);
        let _ = QueryPerformanceFrequency(&mut per_second);
    }
    (ticks as u128 * u128::from(SECOND) / per_second as u128) as u64
}

/// Keeps COM going on this thread, which everything to do with sound needs.
pub struct Com {
    initialized: bool,
}

impl Com {
    pub fn start() -> Self {
        let initialized = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok();
        Self { initialized }
    }

    /// Apartment-threaded COM guard safe to use on a Win32 UI thread.
    fn start_sta() -> Self {
        let initialized = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }.is_ok();
        Self { initialized }
    }
}

impl Drop for Com {
    fn drop(&mut self) {
        if self.initialized {
            unsafe { CoUninitialize() };
        }
    }
}

/// An active Windows microphone endpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioDevice {
    pub id: String,
    pub name: String,
}

/// Enumerate active capture devices available to Windows.
pub fn list_devices() -> Vec<AudioDevice> {
    let _com = Com::start_sta();
    let mut out = Vec::new();
    unsafe {
        let Ok(enumerator): Result<IMMDeviceEnumerator> =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
        else {
            return out;
        };
        let Ok(collection) = enumerator.EnumAudioEndpoints(eCapture, DEVICE_STATE_ACTIVE) else {
            return out;
        };
        let count = collection.GetCount().unwrap_or(0);
        for index in 0..count {
            let Ok(device) = collection.Item(index) else {
                continue;
            };
            let Some(id) = read_device_id(&device) else {
                continue;
            };
            let name = read_device_name(&device).unwrap_or_else(|| "Microphone".to_string());
            out.push(AudioDevice { id, name });
        }
    }
    out
}

unsafe fn read_device_id(device: &IMMDevice) -> Option<String> {
    let raw = device.GetId().ok()?;
    let id = raw.to_string().ok();
    CoTaskMemFree(Some(raw.0.cast()));
    id.filter(|s| !s.is_empty())
}

unsafe fn read_device_name(device: &IMMDevice) -> Option<String> {
    let store = device.OpenPropertyStore(STGM_READ).ok()?;
    let mut prop = store.GetValue(&PKEY_Device_FriendlyName).ok()?;
    let name = match PropVariantToStringAlloc(&prop) {
        Ok(raw) => {
            let text = raw.to_string().ok();
            CoTaskMemFree(Some(raw.0.cast()));
            text
        }
        Err(_) => None,
    };
    let _ = PropVariantClear(&mut prop);
    name.map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

unsafe fn select_endpoint(
    devices: &IMMDeviceEnumerator,
    device_id: Option<&str>,
) -> Result<IMMDevice> {
    if let Some(id) = device_id.map(str::trim).filter(|s| !s.is_empty()) {
        let wide: Vec<u16> = id.encode_utf16().chain(std::iter::once(0)).collect();
        if let Ok(device) = devices.GetDevice(PCWSTR(wide.as_ptr())) {
            if device.GetState().is_ok_and(|state| state == DEVICE_STATE_ACTIVE) {
                return Ok(device);
            }
        }
    }
    devices.GetDefaultAudioEndpoint(eCapture, eConsole)
}

/// A microphone, recording from the moment it is opened until it is dropped.
pub struct Microphone {
    capture: IAudioCaptureClient,
    client: IAudioClient,
    arrived: Owned<HANDLE>,
}

impl Microphone {
    /// Open the preferred capture device (or the system default when `device_id` is `None`
    /// or the preferred device is currently disconnected).
    pub fn open(device_id: Option<&str>) -> Result<Self> {
        // Long enough that a busy computer can't tear holes in the recording.
        const BUFFER: i64 = SECOND as i64 / 5;
        const FLOAT: u16 = 3;
        const FORMAT: WAVEFORMATEX = WAVEFORMATEX {
            wFormatTag: FLOAT,
            nChannels: 1,
            nSamplesPerSec: TARGET_SAMPLE_RATE,
            nAvgBytesPerSec: TARGET_SAMPLE_RATE * 4,
            nBlockAlign: 4,
            wBitsPerSample: 32,
            cbSize: 0,
        };

        unsafe {
            let devices: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
            let endpoint = select_endpoint(&devices, device_id)?;
            let client: IAudioClient = endpoint.Activate(CLSCTX_ALL, None)?;
            // Laptops treat dictation specially: they listen towards the person in front, even out
            // the volume, and take out what comes from their own speakers. Without asking, only
            // some of that is on, or none.
            if let Ok(client) = client.cast::<IAudioClient2>() {
                let _ = client.SetClientProperties(&AudioClientProperties {
                    cbSize: size_of::<AudioClientProperties>() as u32,
                    bIsOffload: false.into(),
                    eCategory: AudioCategory_Speech,
                    Options: AUDCLNT_STREAMOPTIONS_NONE,
                });
            }
            // Windows turns whatever the hardware records into what speech models want.
            client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                AUDCLNT_STREAMFLAGS_EVENTCALLBACK
                    | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                    | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
                BUFFER,
                0,
                &FORMAT,
                None,
            )?;
            let arrived = Owned::new(CreateEventW(None, false, false, None)?);
            client.SetEventHandle(*arrived)?;
            let capture = client.GetService()?;
            client.Start()?;
            Ok(Self {
                capture,
                client,
                arrived,
            })
        }
    }

    /// Wait for sound and pass it on, together with the time its last sample was heard.
    pub fn listen(&self, mut hear: impl FnMut(&[f32], u64)) -> Result<()> {
        const PATIENCE_MS: u32 = 50;

        unsafe {
            WaitForSingleObject(*self.arrived, PATIENCE_MS);
            while self.capture.GetNextPacketSize()? > 0 {
                let (mut data, mut frames, mut flags, mut heard_at) = (ptr::null_mut(), 0, 0, 0);
                self.capture.GetBuffer(&mut data, &mut frames, &mut flags, None, Some(&mut heard_at))?;
                if frames == 0 {
                    break;
                }
                let heard_until = heard_at + u64::from(frames) * SECOND / u64::from(TARGET_SAMPLE_RATE);
                if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 {
                    hear(&vec![0.0; frames as usize], heard_until);
                } else {
                    hear(std::slice::from_raw_parts(data.cast(), frames as usize), heard_until);
                }
                self.capture.ReleaseBuffer(frames)?;
            }
        }
        Ok(())
    }
}

impl Drop for Microphone {
    fn drop(&mut self) {
        let _ = unsafe { self.client.Stop() };
    }
}

/// What stopped the microphone, in words that fit on the pill.
pub fn problem(code: HRESULT) -> &'static str {
    match code {
        E_ACCESSDENIED => "Mic access is off",
        AUDCLNT_E_DEVICE_IN_USE => "Mic is in use",
        AUDCLNT_E_DEVICE_INVALIDATED => "Mic disconnected",
        _ if code == ERROR_NOT_FOUND.to_hresult() => "No microphone found",
        _ => "Mic isn't working",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn problems_are_said_in_words_that_fit_the_pill() {
        assert_eq!(problem(AUDCLNT_E_DEVICE_IN_USE), "Mic is in use");
        // What Windows answers when desktop apps are not allowed to use the microphone.
        assert_eq!(problem(HRESULT(0x8007_0005u32 as i32)), "Mic access is off");
        assert_eq!(problem(HRESULT(0x8007_0490u32 as i32)), "No microphone found");
        assert_eq!(problem(HRESULT(-1)), "Mic isn't working");
    }

    #[test]
    fn the_clock_runs_in_ten_millionths_of_a_second() {
        let start = now();
        std::thread::sleep(std::time::Duration::from_millis(50));
        let passed = now() - start;
        assert!((SECOND / 20..SECOND / 2).contains(&passed), "{passed}");
    }

    #[test]
    fn enumerated_devices_have_non_empty_ids_and_names() {
        for device in list_devices() {
            assert!(!device.id.is_empty());
            assert!(!device.name.is_empty());
        }
    }
}
