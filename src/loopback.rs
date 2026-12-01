//! What a stream sounds like, with Windows' per-process audio capture (Windows 10 2004 and later): a display's stream
//! gets everything the PC plays except Dancord itself, so the call isn't sent back into it; a window's, that app alone.
//! 48 kHz stereo, as Opus wants it.

use std::collections::VecDeque;
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::Win32::System::Com::{BLOB, COINIT_MULTITHREADED, CoInitializeEx};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows::Win32::System::Variant::VT_BLOB;
use windows::core::{Interface, Result};

pub const RATE: u32 = 48_000;

/// Says when Windows has finished setting up the capture (it does that on a thread of its own).
#[windows_core::implement(IActivateAudioInterfaceCompletionHandler)]
struct Activated(std::sync::mpsc::SyncSender<()>);

impl IActivateAudioInterfaceCompletionHandler_Impl for Activated_Impl {
    fn ActivateCompleted(&self, _: windows_core::Ref<IActivateAudioInterfaceAsyncOperation>) -> Result<()> {
        let _ = self.0.try_send(());
        Ok(())
    }
}

pub struct Loopback {
    client: IAudioClient,
    capture: IAudioCaptureClient,
    event: HANDLE,
    queued: VecDeque<f32>, // interleaved stereo samples captured but not yet read
}

impl Loopback {
    /// `include`: the process tree of `pid` only; else everything except it.
    pub fn new(pid: u32, include: bool) -> Result<Self> {
        // SAFETY: COM and WASAPI calls with arguments that outlive them: `params` is alive until activation completes
        // (we wait for it), the format until Initialize returns; the event handle is closed in Drop
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let mode = if include { PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE } else { PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE };
            let params = Box::new(AUDIOCLIENT_ACTIVATION_PARAMS {
                ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
                Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
                    ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS { TargetProcessId: pid, ProcessLoopbackMode: mode },
                },
            });
            let mut prop = PROPVARIANT::default();
            {
                let inner = &mut *prop.Anonymous.Anonymous;
                inner.vt = VT_BLOB;
                inner.Anonymous.blob = BLOB { cbSize: size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>() as u32, pBlobData: &*params as *const _ as *mut u8 };
            }
            let (done, wait) = std::sync::mpsc::sync_channel(1);
            let handler: IActivateAudioInterfaceCompletionHandler = Activated(done).into();
            let op = ActivateAudioInterfaceAsync(VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK, &IAudioClient::IID, Some(&prop), &handler);
            // the blob points into `params`, not memory PROPVARIANT owns: it mustn't free it, whether that worked or not
            std::mem::forget(prop);
            let op = op?;
            if wait.recv_timeout(std::time::Duration::from_secs(5)).is_err() {
                std::mem::forget(params); // Windows may still read it: never free it under it
                return Err(windows::core::Error::new(windows::Win32::Foundation::E_FAIL, "audio capture didn't start"));
            }
            let (mut hr, mut iface) = (windows::core::HRESULT(0), None);
            op.GetActivateResult(&mut hr, &mut iface)?;
            hr.ok()?;
            let client: IAudioClient = iface.ok_or_else(|| windows::core::Error::new(windows::Win32::Foundation::E_FAIL, "no audio client"))?.cast()?;
            let format = WAVEFORMATEX { wFormatTag: WAVE_FORMAT_PCM as u16, nChannels: 2, nSamplesPerSec: RATE, wBitsPerSample: 16,
                nBlockAlign: 4, nAvgBytesPerSec: RATE * 4, cbSize: 0 };
            client.Initialize(AUDCLNT_SHAREMODE_SHARED,
                AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_EVENTCALLBACK | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
                200_000, 0, &format, None)?; // a 20 ms buffer
            let event = CreateEventW(None, false, false, None)?;
            let made = (|| {
                client.SetEventHandle(event)?;
                let capture: IAudioCaptureClient = client.GetService()?;
                client.Start()?;
                Ok(capture)
            })();
            match made {
                Ok(capture) => Ok(Loopback { client, capture, event, queued: VecDeque::new() }),
                Err(e) => { let _ = CloseHandle(event); Err(e) }
            }
        }
    }

    /// Fills `out` (interleaved stereo) with what's playing, waiting for it; silence while nothing plays.
    pub fn read(&mut self, out: &mut [f32]) -> Result<()> {
        while self.queued.len() < out.len() {
            // SAFETY: WASAPI capture: each buffer is read within GetBuffer/ReleaseBuffer and only as long as it says
            unsafe {
                if WaitForSingleObject(self.event, 100) != WAIT_OBJECT_0 {
                    // nothing is playing: the capture goes quiet rather than sending silence, so pace with it ourselves
                    self.queued.extend(std::iter::repeat_n(0.0, out.len()));
                    continue;
                }
                while self.capture.GetNextPacketSize()? > 0 {
                    let (mut data, mut frames, mut flags) = (std::ptr::null_mut(), 0u32, 0u32);
                    self.capture.GetBuffer(&mut data, &mut frames, &mut flags, None, None)?;
                    if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 || data.is_null() {
                        self.queued.extend(std::iter::repeat_n(0.0, frames as usize * 2));
                    } else {
                        let pcm = std::slice::from_raw_parts(data as *const i16, frames as usize * 2);
                        self.queued.extend(pcm.iter().map(|&s| s as f32 / 32768.0));
                    }
                    self.capture.ReleaseBuffer(frames)?;
                }
            }
        }
        let n = out.len();
        for (o, s) in out.iter_mut().zip(self.queued.drain(..n)) { *o = s; }
        Ok(())
    }
}

impl Drop for Loopback {
    fn drop(&mut self) {
        // SAFETY: stops the capture this object started and closes its own event
        unsafe {
            let _ = self.client.Stop();
            let _ = CloseHandle(self.event);
        }
    }
}

#[cfg(test)]
mod tests {
    /// Needs Windows 10 2004+: `cargo test --release loopback_ -- --ignored --nocapture` captures half a second of
    /// everything this PC plays except this test.
    #[test]
    #[ignore]
    fn loopback_captures() {
        let mut cap = super::Loopback::new(std::process::id(), false).unwrap();
        let start = std::time::Instant::now();
        let mut pcm = vec![0f32; 960 * 2];
        for _ in 0..25 { cap.read(&mut pcm).unwrap(); }
        let loudest = pcm.iter().fold(0f32, |m, s| m.max(s.abs()));
        println!("25 frames in {:?}, loudest sample in the last {loudest}", start.elapsed());
    }
}
