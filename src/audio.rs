//! WASAPI streams on the recording thread. All devices use the same 100 ns clock.
use std::{
    fs::File,
    io::{self, BufWriter, Seek, SeekFrom, Write},
    path::Path,
    sync::{
        atomic::{AtomicU32, Ordering},
        mpsc, Arc, OnceLock,
    },
    time::Duration,
};
use windows::Win32::{Media::Audio::*, System::Com::*};

const SECOND: u64 = 10_000_000;

#[link(name = "kernel32")]
extern "system" {
    fn QueryPerformanceCounter(value: *mut i64) -> i32;
    fn QueryPerformanceFrequency(value: *mut i64) -> i32;
}

pub fn now() -> u64 {
    static RATE: OnceLock<i64> = OnceLock::new();
    let frequency = *RATE.get_or_init(|| {
        let mut f = 0;
        unsafe {
            QueryPerformanceFrequency(&mut f);
        }
        f
    });
    let mut ticks = 0;
    unsafe {
        QueryPerformanceCounter(&mut ticks);
    }
    (ticks as u128 * SECOND as u128 / frequency as u128) as u64
}

pub struct Apartment;
impl Apartment {
    pub fn enter() -> Result<Self, String> {
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).ok() }.map_err(|e| e.to_string())?;
        Ok(Self)
    }
}
impl Drop for Apartment {
    fn drop(&mut self) {
        unsafe { CoUninitialize() }
    }
}

// RF64 keeps the size of each PCM stream and its sample count in the ds64 chunk.
fn header(w: &mut impl Write, fmt: &[u8], block: u64, frames: u64) -> io::Result<()> {
    let bytes = frames * block;
    w.write_all(b"RF64\xff\xff\xff\xffWAVEds64")?;
    w.write_all(&28u32.to_le_bytes())?;
    w.write_all(&(bytes + 56 + fmt.len() as u64).to_le_bytes())?;
    w.write_all(&bytes.to_le_bytes())?;
    w.write_all(&frames.to_le_bytes())?;
    w.write_all(&0u32.to_le_bytes())?;
    w.write_all(b"fmt ")?;
    w.write_all(&(fmt.len() as u32).to_le_bytes())?;
    w.write_all(fmt)?;
    w.write_all(b"data\xff\xff\xff\xff")
}

struct Wave {
    file: BufWriter<File>,
    fmt: Vec<u8>,
    rate: u64,
    block: u64,
    frames: u64,
}

impl Wave {
    fn new(path: &Path, fmt: Vec<u8>, rate: u64, block: u64) -> io::Result<Self> {
        let mut file = BufWriter::with_capacity(65536, File::create(path)?);
        header(&mut file, &fmt, block, 0)?;
        Ok(Self {
            file,
            fmt,
            rate,
            block,
            frames: 0,
        })
    }
    fn pad_to(&mut self, target: u64) -> io::Result<()> {
        static SILENCE: [u8; 65536] = [0; 65536];
        let mut left = target.saturating_sub(self.frames) * self.block;
        while left != 0 {
            let count = left.min(SILENCE.len() as u64);
            self.file.write_all(&SILENCE[..count as usize])?;
            left -= count;
        }
        self.frames = self.frames.max(target);
        Ok(())
    }
    fn packet(&mut self, start: i64, count: u32, samples: Option<&[u8]>) -> io::Result<()> {
        // Ignore submillisecond timestamp jitter. Trim overlap at the segment boundaries.
        let delta = start - self.frames as i64;
        let start = if delta.unsigned_abs() < self.rate / 1000 {
            self.frames as i64
        } else {
            start
        };
        self.pad_to(start.max(0) as u64)?;
        let skip = (self.frames as i64 - start).max(0) as u64;
        if skip >= count as u64 {
            return Ok(());
        }
        let target = self.frames + count as u64 - skip;
        if let Some(bytes) = samples {
            self.file
                .write_all(&bytes[(skip * self.block) as usize..])?;
            self.frames = target;
            Ok(())
        } else {
            self.pad_to(target)
        }
    }
    fn finish(mut self, frames: u64) -> io::Result<()> {
        self.pad_to(frames)?;
        self.file.flush()?;
        if self.frames > frames {
            self.file
                .get_ref()
                .set_len(64 + self.fmt.len() as u64 + frames * self.block)?;
        }
        self.file.seek(SeekFrom::Start(0))?;
        header(&mut self.file, &self.fmt, self.block, frames)?;
        self.file.flush()
    }
}

#[derive(Clone, Default)]
pub struct Devices {
    pub speakers: Vec<(String, String)>,
    pub microphones: Vec<(String, String)>,
}

pub fn devices() -> Result<Devices, String> {
    let _com = Apartment::enter()?;
    let list = |flow| -> windows::core::Result<Vec<(String, String)>> {
        use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
        unsafe {
            let en: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
            let endpoints = en.EnumAudioEndpoints(flow, DEVICE_STATE_ACTIVE)?;
            let mut result = vec![];
            for i in 0..endpoints.GetCount()? {
                let d = endpoints.Item(i)?;
                let raw = d.GetId()?;
                let id = raw.to_string();
                CoTaskMemFree(Some(raw.0.cast()));
                if let Ok(id) = id {
                    let name = d
                        .OpenPropertyStore(STGM_READ)?
                        .GetValue(&PKEY_Device_FriendlyName)?
                        .to_string();
                    result.push((id, name));
                }
            }
            Ok(result)
        }
    };
    Ok(Devices {
        speakers: list(eRender).map_err(|e| e.to_string())?,
        microphones: list(eCapture).map_err(|e| e.to_string())?,
    })
}

fn peak_level(fmt: &[u8], data: &[u8]) -> f32 {
    let mut codec = u16::from_le_bytes([fmt[0], fmt[1]]);
    if codec == 0xfffe && fmt.len() >= 40 {
        codec = u16::from_le_bytes([fmt[24], fmt[25]]);
    }
    let bits = u16::from_le_bytes([fmt[14], fmt[15]]);
    match (codec, bits) {
        (3, 32) => data
            .chunks_exact(4)
            .map(|p| f32::from_le_bytes(p.try_into().unwrap()).abs())
            .fold(0.0, f32::max),
        (1, 16) => data
            .chunks_exact(2)
            .map(|p| i16::from_le_bytes(p.try_into().unwrap()).unsigned_abs() as f32 / 32768.)
            .fold(0.0, f32::max),
        (1, 24) => data
            .chunks_exact(3)
            .map(|p| i32::from_le_bytes([0, p[0], p[1], p[2]]).unsigned_abs() as f32 / 2147483648.)
            .fold(0.0, f32::max),
        (1, 32) => data
            .chunks_exact(4)
            .map(|p| i32::from_le_bytes(p.try_into().unwrap()).unsigned_abs() as f32 / 2147483648.)
            .fold(0.0, f32::max),
        _ => 0.,
    }
}

#[windows_core::implement(IActivateAudioInterfaceCompletionHandler)]
struct Activated(std::sync::mpsc::Sender<()>);
impl IActivateAudioInterfaceCompletionHandler_Impl for Activated_Impl {
    fn ActivateCompleted(
        &self,
        _: Option<&IActivateAudioInterfaceAsyncOperation>,
    ) -> windows_core::Result<()> {
        let _ = self.0.send(());
        Ok(())
    }
}

// Windows Application Loopback returns audio for the selected process and its child processes.
// A failed process activation is an error, never a reason to record the entire machine.
unsafe fn process_client(pid: u32) -> Result<IAudioClient, Box<dyn std::error::Error>> {
    use windows_core::{Interface, HRESULT, PROPVARIANT};
    let mut parameters = AUDIOCLIENT_ACTIVATION_PARAMS {
        ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
        Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
            ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                TargetProcessId: pid,
                ProcessLoopbackMode: PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE,
            },
        },
    };
    let mut raw: windows_core::imp::PROPVARIANT = std::mem::zeroed();
    raw.Anonymous.Anonymous.vt = 65; // VT_BLOB, storage borrowed from parameters.
    raw.Anonymous.Anonymous.Anonymous.blob = windows_core::imp::BLOB {
        cbSize: std::mem::size_of_val(&parameters) as u32,
        pBlobData: std::ptr::addr_of_mut!(parameters).cast(),
    };
    let value = std::mem::ManuallyDrop::new(PROPVARIANT::from_raw(raw));
    let (tx, rx) = std::sync::mpsc::channel();
    let ready: IActivateAudioInterfaceCompletionHandler = Activated(tx).into();
    let op = ActivateAudioInterfaceAsync(
        VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
        &IAudioClient::IID,
        Some(&*value),
        &ready,
    )?;
    rx.recv_timeout(std::time::Duration::from_secs(5))?;
    let mut status = HRESULT::default();
    let mut object = None;
    op.GetActivateResult(&mut status, &mut object)?;
    status.ok()?;
    Ok(object.ok_or("无法打开所选窗口的音频")?.cast()?)
}

// Shared WASAPI packet reader. Only Input owns a file. Preview publishes
// a scalar peak and releases the audio packet in the same polling cycle.
struct Stream {
    capture: IAudioCaptureClient,
    client: IAudioClient,
    fmt: Vec<u8>,
    rate: u64,
    block: u64,
}

impl Stream {
    fn open(
        mic: bool,
        device_id: &str,
        window_pid: Option<u32>,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        unsafe {
            let (client, bytes, rate, block) = if let Some(pid) = window_pid.filter(|_| !mic) {
                let client = process_client(pid)?;
                let fmt = WAVEFORMATEX {
                    wFormatTag: 1,
                    nChannels: 2,
                    nSamplesPerSec: 44100,
                    nAvgBytesPerSec: 176400,
                    nBlockAlign: 4,
                    wBitsPerSample: 16,
                    cbSize: 0,
                };
                client.Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
                    0,
                    0,
                    &fmt,
                    None,
                )?;
                let bytes =
                    std::slice::from_raw_parts(std::ptr::addr_of!(fmt).cast::<u8>(), 18).to_vec();
                (client, bytes, 44100, 4)
            } else {
                let en: IMMDeviceEnumerator =
                    CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
                let device = if device_id.is_empty() {
                    en.GetDefaultAudioEndpoint(if mic { eCapture } else { eRender }, eConsole)?
                } else {
                    let id: Vec<u16> = device_id.encode_utf16().chain(Some(0)).collect();
                    en.GetDevice(windows::core::PCWSTR(id.as_ptr()))?
                };
                let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
                let fmt = client.GetMixFormat()?;
                let block = (*fmt).nBlockAlign as u64;
                let rate = (*fmt).nSamplesPerSec as u64;
                let len = 18 + (*fmt).cbSize as usize;
                let bytes = std::slice::from_raw_parts(fmt as *const u8, len).to_vec();
                let flags = if mic { 0 } else { AUDCLNT_STREAMFLAGS_LOOPBACK };
                let init = client.Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    flags,
                    2 * SECOND as i64,
                    0,
                    fmt,
                    None,
                );
                CoTaskMemFree(Some(fmt as *const _));
                init?;
                (client, bytes, rate, block)
            };
            let capture: IAudioCaptureClient = client.GetService()?;
            Ok(Self {
                client,
                capture,
                fmt: bytes,
                rate,
                block,
            })
        }
    }

    fn read(
        &self,
        muted: bool,
        mut consume: impl FnMut(u64, u32, Option<&[u8]>) -> io::Result<()>,
    ) -> Result<f32, Box<dyn std::error::Error>> {
        let mut peak = 0.0_f32;
        unsafe {
            while self.capture.GetNextPacketSize()? > 0 {
                let mut data = std::ptr::null_mut();
                let (mut count, mut flags, mut stamp) = (0, 0, 0);
                self.capture.GetBuffer(
                    &mut data,
                    &mut count,
                    &mut flags,
                    None,
                    Some(&mut stamp),
                )?;
                if stamp == 0 || flags & AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR.0 as u32 != 0 {
                    stamp = now().saturating_sub(count as u64 * SECOND / self.rate);
                }
                let samples =
                    if muted || count == 0 || flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 {
                        None
                    } else {
                        Some(std::slice::from_raw_parts(
                            data,
                            (count as u64 * self.block) as usize,
                        ))
                    };
                if let Some(data) = samples {
                    peak = peak.max(peak_level(&self.fmt, data));
                }
                let result = consume(stamp, count, samples);
                self.capture.ReleaseBuffer(count)?;
                result?;
            }
        }
        Ok(peak)
    }
}

pub struct Preview {
    pub device: String,
    pub pid: Option<u32>,
    level: Arc<AtomicU32>,
    failure: mpsc::Receiver<String>,
    // Disconnecting this channel wakes the worker even during silence.
    _stop: mpsc::Sender<()>,
}

impl Preview {
    pub fn start(mic: bool, device: &str, pid: Option<u32>) -> Self {
        let level = Arc::new(AtomicU32::new(0));
        let meter = level.clone();
        let (stop, rx) = mpsc::channel();
        let (errors, failure) = mpsc::channel();
        let endpoint = device.to_owned();
        std::thread::spawn(move || {
            let run = || -> Result<(), Box<dyn std::error::Error>> {
                let _com = Apartment::enter()?;
                let stream = Stream::open(mic, &endpoint, pid)?;
                if rx.try_recv() == Err(mpsc::TryRecvError::Disconnected) {
                    return Ok(());
                }
                unsafe {
                    stream.client.Start()?;
                }
                while matches!(
                    rx.recv_timeout(Duration::from_millis(32)),
                    Err(mpsc::RecvTimeoutError::Timeout)
                ) {
                    let peak = stream.read(false, |_, _, _| Ok(()))?;
                    meter.store(peak.to_bits(), Ordering::Relaxed);
                }
                unsafe {
                    stream.client.Stop()?;
                }
                Ok(())
            };
            if let Err(e) = run() {
                meter.store(0, Ordering::Relaxed);
                let denied = e
                    .downcast_ref::<windows_core::Error>()
                    .is_some_and(|err| err.code() == windows::Win32::Foundation::E_ACCESSDENIED);
                let message = if mic && denied {
                    super::MIC_DENIED.to_owned()
                } else {
                    let name = if mic {
                        "麦克风"
                    } else if pid.is_some() {
                        "窗口声音"
                    } else {
                        "系统声音"
                    };
                    format!("{name}电平预览失败，{e}")
                };
                let _ = errors.send(message);
            }
        });
        Self {
            device: device.to_owned(),
            pid,
            level,
            failure,
            _stop: stop,
        }
    }

    pub fn peak(&self) -> f32 {
        f32::from_bits(self.level.load(Ordering::Relaxed))
    }

    pub fn take_error(&self) -> Option<String> {
        self.failure.try_recv().ok()
    }
}

pub struct Input {
    pub mic: bool,
    pub muted: bool,
    pub peak: f32,
    stream: Stream,
    wave: Wave,
}

impl Input {
    pub fn open(
        path: &Path,
        mic: bool,
        device_id: &str,
        window_pid: Option<u32>,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let stream = Stream::open(mic, device_id, window_pid)?;
        let wave = Wave::new(path, stream.fmt.clone(), stream.rate, stream.block)?;
        unsafe {
            stream.client.Start()?;
        }
        Ok(Self {
            mic,
            muted: false,
            peak: 0.0,
            stream,
            wave,
        })
    }

    pub fn drain(&mut self, origin: u64) -> Result<(), Box<dyn std::error::Error>> {
        let wave = &mut self.wave;
        let peak = self.stream.read(self.muted, |stamp, count, samples| {
            let start =
                ((stamp as i128 - origin as i128) * wave.rate as i128 / SECOND as i128) as i64;
            wave.packet(start, count, samples)
        })?;
        self.peak = self.peak.max(peak);
        // Loopback can deliver no packets at all during silence.
        let elapsed = now().saturating_sub(origin);
        if elapsed * wave.rate / SECOND > wave.frames + wave.rate * 2 {
            wave.pad_to(elapsed * wave.rate / SECOND - wave.rate)?;
        }
        Ok(())
    }

    pub fn stop(&mut self, origin: u64) -> Result<(), Box<dyn std::error::Error>> {
        unsafe {
            self.stream.client.Stop()?;
        }
        self.drain(origin)
    }

    pub fn silence_part(&self, path: &Path, duration: Duration) -> io::Result<()> {
        let frames = (duration.as_secs_f64() * self.wave.rate as f64).round() as u64;
        let mut file = File::create(path)?;
        header(&mut file, &self.wave.fmt, self.wave.block, frames)?;
        file.set_len(64 + self.wave.fmt.len() as u64 + frames * self.wave.block)
    }
    pub fn finish(self, duration: std::time::Duration) -> io::Result<()> {
        let frames = (duration.as_secs_f64() * self.wave.rate as f64).round() as u64;
        self.wave.finish(frames)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn meter_reads_integer_and_float_pcm() {
        let mut fmt = [0; 40];
        fmt[0] = 1;
        fmt[14] = 16;
        assert_eq!(peak_level(&fmt, &[0, 0, 0, 64]), 0.5);
        fmt[0] = 254;
        fmt[1] = 255;
        fmt[14] = 32;
        fmt[24] = 3;
        assert_eq!(peak_level(&fmt, &(-0.75f32).to_le_bytes()), 0.75);
    }
    #[test]
    fn rf64_uses_64_bit_sizes() {
        let mut h = Vec::new();
        let frames = 24 * 3600 * 48000u64;
        header(&mut h, &[0; 40], 8, frames).unwrap();
        assert_eq!(h.len(), 104);
        let read = |n| u64::from_le_bytes(h[n..n + 8].try_into().unwrap());
        assert_eq!(read(20), frames * 8 + 96);
        assert_eq!(read(28), frames * 8);
        assert_eq!(read(36), frames);
    }

    #[test]
    #[ignore = "requires Windows process loopback"]
    fn process_only_uses_the_fixture_process() {
        let _apt = Apartment::enter().unwrap();
        let file =
            std::env::temp_dir().join(format!("studio-own-silent-{}.wav", std::process::id()));
        let saved = file.with_extension("prior.wav");
        let mut input = Input::open(&file, false, "", Some(std::process::id())).unwrap();
        let t = now();
        input
            .silence_part(&saved, Duration::from_millis(200))
            .unwrap();
        for _ in 0..8 {
            std::thread::sleep(Duration::from_millis(10));
            input.drain(t).unwrap();
        }
        input.stop(t).unwrap();
        input.finish(Duration::from_millis(100)).unwrap();
        assert_eq!(std::fs::metadata(&saved).unwrap().len(), 82 + 44100 * 4 / 5);
        assert_eq!(std::fs::metadata(&file).unwrap().len(), 82 + 44100 * 4 / 10);
        std::fs::remove_file(file).unwrap();
        std::fs::remove_file(saved).unwrap();
    }

    #[test]
    fn silent_gap_and_overlap() {
        let path = std::env::temp_dir().join(format!("studio-gap-{}.wav", std::process::id()));
        let mut wav = Wave::new(&path, vec![0; 16], 1000, 1).unwrap();
        wav.packet(-1, 3, Some(&[9, 1, 2])).unwrap();
        wav.packet(5, 2, Some(&[3, 4])).unwrap();
        wav.packet(6, 2, Some(&[4, 5])).unwrap();
        wav.finish(7).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        assert_eq!(&bytes[80..], &[1, 2, 0, 0, 0, 3, 4]);
        std::fs::remove_file(path).unwrap();
    }
}

// Offline smoke test for the exact same RF64 writer and export path as live capture.
pub fn test_tone(path: &Path, duration: std::time::Duration, frequency: f32) -> io::Result<()> {
    let rate = 48000;
    let frames = (duration.as_secs_f64() * rate as f64).round() as u64;
    let fmt = vec![1, 0, 1, 0, 128, 187, 0, 0, 0, 119, 1, 0, 2, 0, 16, 0];
    let mut wave = Wave::new(path, fmt, rate, 2)?;
    for i in 0..frames {
        let angle = std::f32::consts::TAU * frequency * i as f32 / rate as f32;
        let sample = (angle.sin() * 3000.) as i16;
        wave.file.write_all(&sample.to_le_bytes())?;
    }
    wave.frames = frames;
    wave.finish(frames)
}
