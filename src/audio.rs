//! Watches one microphone's Windows mute state.
//!
//! The mute flag lives on the Windows audio endpoint, so it changes the same
//! way no matter who flips it: silence! or another mute app, the Windows sound
//! settings, or a headset button that reports to Windows. With two-way sync
//! the tray also sets that flag when Discord is muted by hand. The COM callbacks
//! only post window messages; all real work happens on the tray thread.
use anyhow::{Context, Result};
use windows::{
    Win32::{
        Devices::FunctionDiscovery::PKEY_Device_FriendlyName,
        Foundation::{HWND, LPARAM, WPARAM},
        Media::Audio::{
            AUDIO_VOLUME_NOTIFICATION_DATA, DEVICE_STATE, DEVICE_STATE_ACTIVE, EDataFlow, ERole,
            Endpoints::{IAudioEndpointVolume, IAudioEndpointVolumeCallback},
            IMMDevice, IMMDeviceEnumerator, IMMNotificationClient, MMDeviceEnumerator, eCapture,
            eConsole,
        },
        System::Com::{CLSCTX_ALL, CoCreateInstance, CoTaskMemFree, STGM_READ},
        UI::{
            Shell::PropertiesSystem::PROPERTYKEY,
            WindowsAndMessaging::{PostMessageW, WM_APP},
        },
    },
    core::PCWSTR,
};

pub const WM_MIC_MUTE_CHANGED: u32 = WM_APP + 1;
pub const WM_MIC_DEVICES_CHANGED: u32 = WM_APP + 2;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Device {
    pub id: String,
    pub name: String,
    pub is_default: bool,
}

fn enumerator() -> Result<IMMDeviceEnumerator> {
    unsafe {
        CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
            .context("create audio device enumerator")
    }
}

fn device_id(device: &IMMDevice) -> Result<String> {
    unsafe {
        let id = device.GetId().context("read endpoint id")?;
        let text = id.to_string().unwrap_or_default();
        CoTaskMemFree(Some(id.0 as *const _));
        Ok(text)
    }
}

fn device_name(device: &IMMDevice) -> String {
    unsafe {
        device
            .OpenPropertyStore(STGM_READ)
            .ok()
            .and_then(|store| store.GetValue(&PKEY_Device_FriendlyName).ok())
            .map(|value| value.to_string())
            .filter(|name| !name.trim().is_empty())
            .unwrap_or_else(|| "Microphone".to_string())
    }
}

fn default_device(enumerator: &IMMDeviceEnumerator) -> Result<IMMDevice> {
    unsafe { enumerator.GetDefaultAudioEndpoint(eCapture, eConsole) }
        .context("no default microphone")
}

/// Active microphones, for the tray menu.
pub fn devices() -> Result<Vec<Device>> {
    let enumerator = enumerator()?;
    let default_id = default_device(&enumerator)
        .ok()
        .and_then(|device| device_id(&device).ok());
    unsafe {
        let collection = enumerator
            .EnumAudioEndpoints(eCapture, DEVICE_STATE_ACTIVE)
            .context("list microphones")?;
        let count = collection.GetCount()?;
        let mut devices = Vec::with_capacity(count as usize);
        for index in 0..count {
            let device = collection.Item(index)?;
            let id = device_id(&device)?;
            devices.push(Device {
                is_default: default_id.as_deref() == Some(id.as_str()),
                name: device_name(&device),
                id,
            });
        }
        Ok(devices)
    }
}

fn post(hwnd: HWND, message: u32) {
    unsafe {
        let _ = PostMessageW(hwnd, message, WPARAM(0), LPARAM(0));
    }
}

pub struct MicWatcher {
    enumerator: IMMDeviceEnumerator,
    endpoint_callback: IMMNotificationClient,
    volume_callback: IAudioEndpointVolumeCallback,
    volume: Option<IAudioEndpointVolume>,
    /// Endpoint currently watched.
    pub device_id: Option<String>,
    pub device_name: String,
}

impl MicWatcher {
    pub fn new(hwnd: HWND) -> Result<Self> {
        let enumerator = enumerator()?;
        let endpoint_callback: IMMNotificationClient =
            windows_core::ComObject::new(DeviceSink { hwnd }).into_interface();
        let volume_callback: IAudioEndpointVolumeCallback =
            windows_core::ComObject::new(VolumeSink { hwnd }).into_interface();
        unsafe {
            enumerator
                .RegisterEndpointNotificationCallback(&endpoint_callback)
                .context("watch audio devices")?;
        }
        Ok(Self {
            enumerator,
            endpoint_callback,
            volume_callback,
            volume: None,
            device_id: None,
            device_name: String::new(),
        })
    }

    /// Watches `wanted` (an endpoint id) when it's active, otherwise the
    /// Windows default microphone. Cheap when nothing changed.
    pub fn bind(&mut self, wanted: &str) -> Result<()> {
        let device = if wanted.is_empty() {
            None
        } else {
            let id: Vec<u16> = wanted.encode_utf16().chain(Some(0)).collect();
            unsafe { self.enumerator.GetDevice(PCWSTR(id.as_ptr())) }
                .ok()
                .filter(|device| unsafe { device.GetState() }.ok() == Some(DEVICE_STATE_ACTIVE))
        };
        let device = match device {
            Some(device) => device,
            None => match default_device(&self.enumerator) {
                Ok(device) => device,
                Err(err) => {
                    self.unbind();
                    return Err(err);
                }
            },
        };
        let id = device_id(&device)?;
        if self.device_id.as_deref() == Some(id.as_str()) && self.volume.is_some() {
            return Ok(());
        }
        let volume: IAudioEndpointVolume = unsafe {
            device
                .Activate(CLSCTX_ALL, None)
                .context("open microphone volume")?
        };
        unsafe {
            volume
                .RegisterControlChangeNotify(&self.volume_callback)
                .context("watch microphone mute")?;
        }
        self.unbind();
        self.volume = Some(volume);
        self.device_name = device_name(&device);
        self.device_id = Some(id);
        Ok(())
    }

    fn unbind(&mut self) {
        if let Some(volume) = self.volume.take() {
            unsafe {
                let _ = volume.UnregisterControlChangeNotify(&self.volume_callback);
            }
        }
        self.device_id = None;
        self.device_name.clear();
    }

    pub fn muted(&self) -> Result<bool> {
        let volume = self.volume.as_ref().context("no microphone")?;
        Ok(unsafe { volume.GetMute() }?.as_bool())
    }

    /// Sets the watched mic's Windows mute flag (two-way sync).
    pub fn set_muted(&self, muted: bool) -> Result<()> {
        let volume = self.volume.as_ref().context("no microphone")?;
        unsafe { volume.SetMute(muted, std::ptr::null()) }.context("set microphone mute")
    }
}

impl Drop for MicWatcher {
    fn drop(&mut self) {
        self.unbind();
        unsafe {
            let _ = self
                .enumerator
                .UnregisterEndpointNotificationCallback(&self.endpoint_callback);
        }
    }
}

#[windows_core::implement(IAudioEndpointVolumeCallback)]
struct VolumeSink {
    hwnd: HWND,
}

impl windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolumeCallback_Impl
    for VolumeSink_Impl
{
    fn OnNotify(&self, _data: *mut AUDIO_VOLUME_NOTIFICATION_DATA) -> windows::core::Result<()> {
        post(self.hwnd, WM_MIC_MUTE_CHANGED);
        Ok(())
    }
}

#[windows_core::implement(IMMNotificationClient)]
struct DeviceSink {
    hwnd: HWND,
}

impl windows::Win32::Media::Audio::IMMNotificationClient_Impl for DeviceSink_Impl {
    fn OnDeviceStateChanged(
        &self,
        _id: &PCWSTR,
        _state: DEVICE_STATE,
    ) -> windows::core::Result<()> {
        post(self.hwnd, WM_MIC_DEVICES_CHANGED);
        Ok(())
    }

    fn OnDeviceAdded(&self, _id: &PCWSTR) -> windows::core::Result<()> {
        post(self.hwnd, WM_MIC_DEVICES_CHANGED);
        Ok(())
    }

    fn OnDeviceRemoved(&self, _id: &PCWSTR) -> windows::core::Result<()> {
        post(self.hwnd, WM_MIC_DEVICES_CHANGED);
        Ok(())
    }

    fn OnDefaultDeviceChanged(
        &self,
        flow: EDataFlow,
        _role: ERole,
        _id: &PCWSTR,
    ) -> windows::core::Result<()> {
        if flow == eCapture {
            post(self.hwnd, WM_MIC_DEVICES_CHANGED);
        }
        Ok(())
    }

    fn OnPropertyValueChanged(
        &self,
        _id: &PCWSTR,
        _key: &PROPERTYKEY,
    ) -> windows::core::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};

    /// Reads (never changes) the default microphone; needs one plugged in.
    #[test]
    #[ignore]
    fn live_reads_default_microphone() {
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).ok().unwrap() };
        let mut watcher = MicWatcher::new(HWND::default()).unwrap();
        watcher.bind("").unwrap();
        let muted = watcher.muted().unwrap();
        println!("{}: muted={muted}", watcher.device_name);
        assert!(watcher.device_id.is_some());
        assert!(!devices().unwrap().is_empty());
    }
}
