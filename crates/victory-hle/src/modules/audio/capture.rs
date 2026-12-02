//! Debugging aid: `VICTORY_AUDIO_CAPTURE=<file.wav>` records what the title
//! plays, 48 kHz stereo 16-bit, through process loopback: our own process
//! tree only, never the rest of the host's mix. Stretches where nothing was
//! played are written as silence, so the file keeps real time.
//!
//! The recorder runs in a child copy of this executable: an audio client
//! in the title's process raises that process's timer resolution, which
//! changes how the title's own waits behave.

use std::fs::File;
use std::io::{self, Seek, SeekFrom, Write};
use std::path::Path;
use std::time::{Duration, Instant};

use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY, AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED,
    AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, AUDCLNT_STREAMFLAGS_LOOPBACK,
    AUDIOCLIENT_ACTIVATION_PARAMS, AUDIOCLIENT_ACTIVATION_PARAMS_0,
    AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK, AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS,
    ActivateAudioInterfaceAsync, IActivateAudioInterfaceAsyncOperation,
    IActivateAudioInterfaceCompletionHandler, IActivateAudioInterfaceCompletionHandler_Impl,
    IAudioCaptureClient, IAudioClient, PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE,
    VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK, WAVE_FORMAT_PCM, WAVEFORMATEX,
};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};
use windows::Win32::Foundation::{
    CloseHandle, HANDLE, WAIT_FAILED, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_SYNCHRONIZE, Sleep, WaitForSingleObject,
};
use windows::core::{HRESULT, IUnknown, Interface, Ref, implement};

const RATE: u32 = 48_000;
const FRAME_BYTES: usize = 4;

/// Convert a loopback QPC timestamp (100 ns units) to audio frames.
/// A discontinuity that moves backwards is treated as the beginning of the
/// recording rather than wrapping into an enormous silence interval.
fn frames_at(qpc: u64, first: u64) -> u64 {
    let ticks = u128::from(qpc.saturating_sub(first));
    (ticks * u128::from(RATE) / 10_000_000).min(u128::from(u64::MAX)) as u64
}

/// Write silence with bounded temporary memory, even after a long suspend
/// or capture discontinuity. The WAV header is patched separately.
fn write_silence(file: &mut impl Write, frames: u64) -> io::Result<()> {
    const ZEROES: [u8; 4096] = [0; 4096];
    let mut bytes = frames
        .checked_mul(FRAME_BYTES as u64)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "silence interval is too large"))?;
    while bytes != 0 {
        let chunk = bytes.min(ZEROES.len() as u64) as usize;
        file.write_all(&ZEROES[..chunk])?;
        bytes -= chunk as u64;
    }
    Ok(())
}

/// Owns the process handle used to stop the recorder if its target exits.
struct TargetProcess(HANDLE);

impl TargetProcess {
    fn has_exited(&self) -> io::Result<bool> {
        process_wait_result(unsafe { WaitForSingleObject(self.0, 0) })
    }
}

impl Drop for TargetProcess {
    fn drop(&mut self) {
        // SAFETY: this type owns the handle returned by OpenProcess.
        unsafe { CloseHandle(self.0) };
    }
}

/// Interpret a process-handle wait without treating API failure as "still running".
fn process_wait_result(result: windows::Win32::Foundation::WAIT_EVENT) -> io::Result<bool> {
    match result {
        WAIT_OBJECT_0 => Ok(true),
        WAIT_TIMEOUT => Ok(false),
        WAIT_FAILED => Err(io::Error::last_os_error()),
        other => Err(io::Error::other(format!(
            "waiting for audio capture target returned {:#x}", other.0
        ))),
    }
}

/// Activation completes asynchronously; the recording thread polls for it.
#[implement(IActivateAudioInterfaceCompletionHandler)]
struct Activated;

impl IActivateAudioInterfaceCompletionHandler_Impl for Activated_Impl {
    fn ActivateCompleted(
        &self,
        _: Ref<IActivateAudioInterfaceAsyncOperation>,
    ) -> windows::core::Result<()> {
        Ok(())
    }
}

/// Names the process to record, in the recorder's environment.
const TARGET: &str = "VICTORY_AUDIO_CAPTURE_OF";

/// Starts the recorder if `VICTORY_AUDIO_CAPTURE` names a file. With this
/// module's debug log, also logs once a second what a `Sleep(1)` takes in
/// this process (the title's millisecond waits get the same).
pub fn start() {
    if tracing::enabled!(tracing::Level::DEBUG) {
        let _ = std::thread::Builder::new()
            .name("victory timing probe".into())
            .spawn(|| {
                loop {
                    std::thread::sleep(Duration::from_secs(1));
                    let at = Instant::now();
                    // SAFETY: plain wait.
                    unsafe { Sleep(1) };
                    let ms = at.elapsed().as_secs_f32() * 1000.0;
                    tracing::debug!(ms, "Sleep(1) took");
                }
            });
    }
    if std::env::var_os("VICTORY_AUDIO_CAPTURE").is_some()
        && let Err(e) = std::env::current_exe().and_then(|exe| {
            std::process::Command::new(exe)
                .env(TARGET, std::process::id().to_string())
                .spawn()
        })
    {
        tracing::warn!("audio capture not started: {e}");
    }
}

/// In the recorder (a child started by [`start`]): records until the
/// target exits and returns true; false in any other process.
pub fn child() -> bool {
    let (Some(pid), Some(path)) = (
        std::env::var(TARGET).ok().and_then(|p| p.parse().ok()),
        std::env::var_os("VICTORY_AUDIO_CAPTURE"),
    ) else {
        return false;
    };
    if let Err(e) = record(pid, Path::new(&path)) {
        tracing::warn!("audio capture stopped: {e}");
    }
    true
}

fn header(frames: u64) -> [u8; 44] {
    let data = u32::try_from(frames.saturating_mul(FRAME_BYTES as u64)).unwrap_or(u32::MAX - 36);
    let mut h = [0u8; 44];
    let fields: [(&[u8], usize); 11] = [
        (b"RIFF", 0),
        (&(36 + data).to_le_bytes(), 4),
        (b"WAVEfmt ", 8),
        (&16u32.to_le_bytes(), 16),
        (&1u16.to_le_bytes(), 20),
        (&2u16.to_le_bytes(), 22),
        (&RATE.to_le_bytes(), 24),
        (&(RATE * FRAME_BYTES as u32).to_le_bytes(), 28),
        (&(FRAME_BYTES as u16).to_le_bytes(), 32),
        (&16u16.to_le_bytes(), 34),
        (b"data", 36),
    ];
    for (bytes, at) in fields {
        h[at..at + bytes.len()].copy_from_slice(bytes);
    }
    h[40..].copy_from_slice(&data.to_le_bytes());
    h
}

#[cfg(test)]
mod tests {
    use super::{frames_at, write_silence};
    use std::io::{self, Write};

    #[derive(Default)]
    struct CountingWriter {
        bytes: u64,
        largest_write: usize,
    }

    impl Write for CountingWriter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            assert!(bytes.iter().all(|byte| *byte == 0));
            self.bytes += bytes.len() as u64;
            self.largest_write = self.largest_write.max(bytes.len());
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn silence_is_streamed_in_fixed_size_chunks() {
        let mut output = CountingWriter::default();
        write_silence(&mut output, 1_000_000).unwrap();
        assert_eq!(output.bytes, 4_000_000);
        assert!(output.largest_write <= 4096);
        assert!(write_silence(&mut output, 0).is_ok());
    }

    #[test]
    fn process_wait_results_distinguish_exit_timeout_and_failure() {
        assert!(super::process_wait_result(windows::Win32::Foundation::WAIT_OBJECT_0).unwrap());
        assert!(!super::process_wait_result(windows::Win32::Foundation::WAIT_TIMEOUT).unwrap());
        assert!(super::process_wait_result(0x80).is_err());
    }

    #[test]
    fn audio_capture_output_obeys_the_repository_asset_policy() {
        let inside = Path::new(env!("CARGO_MANIFEST_DIR")).join("capture.wav");
        assert!(victory_core::ensure_outside_repo(&inside).is_err());

        let outside = tempfile::tempdir().unwrap();
        assert!(victory_core::ensure_outside_repo(&outside.path().join("capture.wav")).is_ok());
    }

    #[test]
    fn timestamp_conversion_handles_backward_and_large_qpc_values() {
        assert_eq!(frames_at(10_000_000, 0), 48_000);
        assert_eq!(frames_at(50, 100), 0);
        assert_eq!(
            frames_at(u64::MAX, 0),
            (u128::from(u64::MAX) * 48_000 / 10_000_000) as u64
        );
    }
}

fn record(pid: u32, path: &Path) -> Result<(), Box<dyn std::error::Error>> {
    // Audio captures are title-derived data and must stay outside the source tree.
    victory_core::ensure_outside_repo(path)?;
    // SAFETY: COM calls with parameters built here; buffers are used only
    // between `GetBuffer` and `ReleaseBuffer`.
    unsafe {
        CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
        let target = TargetProcess(OpenProcess(PROCESS_SYNCHRONIZE, false, pid)?);
        let params = AUDIOCLIENT_ACTIVATION_PARAMS {
            ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
            Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
                ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                    TargetProcessId: pid,
                    ProcessLoopbackMode: PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE,
                },
            },
        };
        /// A `PROPVARIANT` holding a blob (`VT_BLOB`).
        #[repr(C)]
        struct Blob {
            vt: u16,
            reserved: [u16; 3],
            size: u32,
            data: *const AUDIOCLIENT_ACTIVATION_PARAMS,
        }
        let blob = Blob {
            vt: 0x41,
            reserved: [0; 3],
            size: size_of_val(&params) as u32,
            data: &params,
        };
        let handler: IActivateAudioInterfaceCompletionHandler = Activated.into();
        let operation = ActivateAudioInterfaceAsync(
            VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
            &IAudioClient::IID,
            Some((&raw const blob).cast()),
            &handler,
        )?;
        let client = loop {
            // Activation may remain pending while the audio service/device is
            // unavailable. Do not leave a child recorder orphaned after its
            // target title has already exited.
            if target.has_exited()? {
                return Ok(());
            }
            let (mut hr, mut client) = (HRESULT(0), None::<IUnknown>);
            // Fails (`E_ILLEGAL_METHOD_CALL`) until activation completes.
            if operation.GetActivateResult(&mut hr, &mut client).is_ok() {
                hr.ok()?;
                break client.ok_or("no audio client")?.cast::<IAudioClient>()?;
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        let format = WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_PCM as u16,
            nChannels: 2,
            nSamplesPerSec: RATE,
            nAvgBytesPerSec: RATE * FRAME_BYTES as u32,
            nBlockAlign: FRAME_BYTES as u16,
            wBitsPerSample: 16,
            cbSize: 0,
        };
        client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
            10_000_000,
            0,
            &format,
            None,
        )?;
        let capture: IAudioCaptureClient = client.GetService()?;
        let mut file = File::create(path)?;
        file.write_all(&header(0))?;
        client.Start()?;
        tracing::info!(path = %path.display(), "recording the title's audio");

        let (mut written, mut first) = (0u64, None);
        let mut patched = Instant::now();
        loop {
            std::thread::sleep(Duration::from_millis(10));
            let ended = target.has_exited()?;
            while capture.GetNextPacketSize()? > 0 {
                let (mut data, mut frames, mut flags, mut qpc) = (std::ptr::null_mut(), 0, 0, 0);
                capture.GetBuffer(&mut data, &mut frames, &mut flags, None, Some(&mut qpc))?;
                // Where this packet belongs, from its time stamp (100 ns).
                let at = frames_at(qpc, *first.get_or_insert(qpc));
                if at > written.saturating_add(u64::from(RATE / 500)) {
                    tracing::debug!(
                        ms = (at - written).saturating_mul(1000) / u64::from(RATE),
                        "audio capture: nothing played"
                    );
                    write_silence(&mut file, at - written)?;
                    written = at;
                }
                let bytes = usize::try_from(frames)
                    .ok()
                    .and_then(|frames| frames.checked_mul(FRAME_BYTES))
                    .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "capture packet is too large"))?;
                if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 {
                    write_silence(&mut file, u64::from(frames))?;
                } else if bytes != 0 {
                    file.write_all(std::slice::from_raw_parts(data, bytes))?;
                }
                if flags & AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY.0 as u32 != 0 && written > 0 {
                    tracing::debug!("audio capture: discontinuity");
                }
                written = written.saturating_add(u64::from(frames));
                capture.ReleaseBuffer(frames)?;
            }
            if ended || patched.elapsed() >= Duration::from_secs(1) {
                // Valid sizes at any time: runs end by being killed.
                file.seek(SeekFrom::Start(0))?;
                file.write_all(&header(written))?;
                file.seek(SeekFrom::End(0))?;
                patched = Instant::now();
            }
            if ended {
                return Ok(());
            }
        }
    }
}
