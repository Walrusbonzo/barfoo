//! Windows output through WASAPI, with the same interface as the ALSA output (output.rs).
//!
//! A named device (or "default") is opened in exclusive mode: no mixer, no resampling, no
//! volume, so samples reach it unchanged, and compressed formats can go through as IEC 61937
//! bitstreams. The System output (`config::PIPEWIRE_DEVICE`) is shared mode: Windows mixes it
//! with other programs and resamples as needed.

use crate::decode::PcmFormat;
use anyhow::{anyhow, bail, Context, Result};
use std::time::{Duration, Instant};
use windows::core::{GUID, HRESULT};
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Foundation::S_OK;
use windows::Win32::Media::Audio::{
    eMultimedia, eRender, DigitalAudioDisplayDevice, IAudioClient, IAudioRenderClient, IMMDevice, IMMDeviceEnumerator,
    MMDeviceEnumerator, PKEY_AudioEndpoint_FormFactor, AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED,
    AUDCLNT_E_DEVICE_IN_USE, AUDCLNT_E_EXCLUSIVE_MODE_NOT_ALLOWED, AUDCLNT_SHAREMODE_EXCLUSIVE, AUDCLNT_SHAREMODE_SHARED,
    AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, DEVICE_STATE_ACTIVE, WAVEFORMATEX,
    WAVEFORMATEXTENSIBLE, WAVEFORMATEXTENSIBLE_0,
};
use windows::Win32::Media::KernelStreaming::{
    KSDATAFORMAT_SUBTYPE_IEC61937_DOLBY_DIGITAL, KSDATAFORMAT_SUBTYPE_IEC61937_DOLBY_DIGITAL_PLUS,
    KSDATAFORMAT_SUBTYPE_IEC61937_DOLBY_MLP, KSDATAFORMAT_SUBTYPE_IEC61937_DTS, KSDATAFORMAT_SUBTYPE_IEC61937_DTS_HD,
    KSDATAFORMAT_SUBTYPE_PCM,
};
use windows::Win32::System::Com::StructuredStorage::PropVariantToUInt32;
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CoTaskMemFree, CLSCTX_ALL, COINIT_MULTITHREADED, STGM_READ};

const WAVE_FORMAT_EXTENSIBLE: u16 = 0xfffe;

/// How long the device may take nothing before it counts as stuck.
const STALLED: Duration = Duration::from_secs(3);

/// Samples as handed to the device.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct SampleFormat {
    /// Bits a sample takes up, and how many of them (the top ones) count.
    container: u16,
    valid: u16,
    shared: bool,
}

impl std::fmt::Debug for SampleFormat {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "S{}LE", self.valid)?;
        if self.container != self.valid {
            write!(f, " in {}", self.container)?;
        }
        f.write_str(if self.shared { " (shared: mixed by Windows)" } else { " (exclusive)" })
    }
}

/// A channel layout to offer the device: its WASAPI mask, and for each device channel the
/// source channel feeding it (None: silence).
type Layout = (u32, Vec<Option<usize>>);

pub struct DeviceOut {
    client: IAudioClient,
    render: IAudioRenderClient,
    pub fmt: PcmFormat,
    pub sample_format: SampleFormat,
    map: Vec<Option<usize>>,
    /// Device buffer length in frames.
    frames: u32,
    running: bool,
    buf: Vec<u8>,
}

/// The layouts that carry `chmap` without changing a sample, best first. WASAPI wants channels
/// in ascending mask order; FFmpeg's channel ids are the bit numbers of the same mask.
/// After the source's own layout come the standard ones, as HDMI devices often take only
/// those: side and back surrounds stand in for each other, channels the source lacks are
/// silent, and mono goes to both fronts.
fn layouts(chmap: &[i32], channels: usize) -> Vec<Layout> {
    let mut own = 0u32;
    for c in chmap {
        if !(0..18).contains(c) || own & (1 << c) != 0 {
            own = 0;
            break;
        }
        own |= 1 << c;
    }
    if own == 0 || chmap.len() != channels {
        return vec![(0, (0..channels).map(Some).collect())];
    }
    let find = |c: i32| chmap.iter().position(|s| *s == c);
    let mut all: Vec<Layout> = Vec::new();
    for mask in [own, 0x3, 0x3f, 0x60f, 0x63f] {
        let ids = (0..18).filter(|c| mask & (1 << c) != 0);
        let map: Vec<Option<usize>> = ids
            .map(|c| {
                let twin = match c {
                    4 | 5 => c + 5,
                    9 | 10 => c - 5,
                    _ => return find(c).or(if own == 0x4 && mask == 0x3 { Some(0) } else { None }),
                };
                // The twin only stands in when it has no place of its own.
                find(c).or_else(|| if mask & (1 << twin) == 0 { find(twin) } else { None })
            })
            .collect();
        let complete = (0..channels).all(|s| map.contains(&Some(s)));
        if complete && !all.iter().any(|l| l.0 == mask) {
            all.push((mask, map));
        }
    }
    all
}

/// Interleaved left-justified samples as the device takes them: the top bytes of each, which
/// is every valid bit.
fn pack(samples: &[i32], channels: usize, map: &[Option<usize>], container: u16, buf: &mut Vec<u8>) {
    let skip = 4 - container as usize / 8;
    buf.clear();
    for frame in samples.chunks_exact(channels) {
        for src in map {
            buf.extend_from_slice(&src.map_or(0, |s| frame[s]).to_le_bytes()[skip..]);
        }
    }
}

fn wave(rate: u32, channels: u16, mask: u32, container: u16, valid: u16, kind: GUID) -> WAVEFORMATEXTENSIBLE {
    let block = channels * container / 8;
    WAVEFORMATEXTENSIBLE {
        Format: WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_EXTENSIBLE,
            nChannels: channels,
            nSamplesPerSec: rate,
            nAvgBytesPerSec: rate * block as u32,
            nBlockAlign: block,
            wBitsPerSample: container,
            cbSize: (size_of::<WAVEFORMATEXTENSIBLE>() - size_of::<WAVEFORMATEX>()) as u16,
        },
        Samples: WAVEFORMATEXTENSIBLE_0 { wValidBitsPerSample: valid },
        dwChannelMask: mask,
        SubFormat: kind,
    }
}

/// How Windows names a bitstream of a codec.
fn bitstream(codec: &str) -> Option<GUID> {
    Some(match codec {
        "ac3" => KSDATAFORMAT_SUBTYPE_IEC61937_DOLBY_DIGITAL,
        "eac3" => KSDATAFORMAT_SUBTYPE_IEC61937_DOLBY_DIGITAL_PLUS,
        "dts" => KSDATAFORMAT_SUBTYPE_IEC61937_DTS,
        "dtshd" => KSDATAFORMAT_SUBTYPE_IEC61937_DTS_HD,
        "truehd" => KSDATAFORMAT_SUBTYPE_IEC61937_DOLBY_MLP,
        _ => return None,
    })
}

/// The wave format of a bitstream: 16-bit words on a stereo or 7.1 carrier.
fn bitstream_wave(codec: &str, rate: u32, channels: u16) -> Option<WAVEFORMATEXTENSIBLE> {
    Some(wave(rate, channels, if channels == 8 { 0x63f } else { 0x3 }, 16, 16, bitstream(codec)?))
}

fn supports(client: &IAudioClient, w: &WAVEFORMATEXTENSIBLE) -> HRESULT {
    unsafe { client.IsFormatSupported(AUDCLNT_SHAREMODE_EXCLUSIVE, &w.Format, None) }
}

fn activate(dev: &IMMDevice) -> windows::core::Result<IAudioClient> {
    unsafe { dev.Activate(CLSCTX_ALL, None) }
}

/// Why a device would not open, in words where the reason is a common one.
fn explain(e: windows::core::Error, device: &str) -> anyhow::Error {
    match e.code() {
        AUDCLNT_E_DEVICE_IN_USE => anyhow!("{device} is in use by another program"),
        AUDCLNT_E_EXCLUSIVE_MODE_NOT_ALLOWED => {
            anyhow!("Windows doesn't let programs take exclusive control of {device} (Sound settings > device > Advanced)")
        }
        _ => anyhow!("open {device}: {e}"),
    }
}

/// Start an exclusive stream, with the longest buffer up to `buffer_ms` the driver allows.
fn open_exclusive(dev: &IMMDevice, w: &WAVEFORMATEXTENSIBLE, buffer_ms: u32) -> windows::core::Result<IAudioClient> {
    let mut last = None;
    for ms in [buffer_ms, 200, 100, 50] {
        let client = activate(dev)?;
        let mut period = 0;
        unsafe { client.GetDevicePeriod(Some(&mut period), None)? };
        let init = |c: &IAudioClient, len: i64| unsafe { c.Initialize(AUDCLNT_SHAREMODE_EXCLUSIVE, 0, len, period, &w.Format, None) };
        match init(&client, ms as i64 * 10_000) {
            Ok(()) => return Ok(client),
            // The driver wants a whole number of its own blocks and says how many frames that
            // is; the client can't be used again.
            Err(e) if e.code() == AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED => {
                let frames = unsafe { client.GetBufferSize()? };
                let rate = w.Format.nSamplesPerSec;
                drop(client);
                let client = activate(dev)?;
                match init(&client, (frames as f64 * 1e7 / rate as f64).round() as i64) {
                    Ok(()) => return Ok(client),
                    Err(e) => last = Some(e),
                }
            }
            Err(e) if [AUDCLNT_E_DEVICE_IN_USE, AUDCLNT_E_EXCLUSIVE_MODE_NOT_ALLOWED].contains(&e.code()) => return Err(e),
            Err(e) => last = Some(e),
        }
    }
    Err(last.unwrap())
}

impl DeviceOut {
    pub fn open(device: &str, fmt: &PcmFormat, buffer_ms: u32) -> Result<Self> {
        let dev = find(device)?;
        let channels = fmt.channels as usize;
        let shared = device == crate::config::PIPEWIRE_DEVICE;
        let (client, map, container, valid) = if let Some(codec) = fmt.spdif {
            let w = bitstream_wave(codec, fmt.rate, fmt.channels).filter(|_| !shared).ok_or_else(|| anyhow!("{device} can't take a {codec} bitstream"))?;
            let client = open_exclusive(&dev, &w, buffer_ms).map_err(|e| explain(e, device))?;
            (client, (0..channels).map(Some).collect(), 16, 16)
        } else if shared {
            let client = activate(&dev).map_err(|e| explain(e, device))?;
            let bits = if fmt.bits == 16 { 16 } else { 32 };
            let (mask, map) = layouts(&fmt.chmap, channels).swap_remove(0);
            let w = wave(fmt.rate, fmt.channels, mask, bits, bits, KSDATAFORMAT_SUBTYPE_PCM);
            let flags = AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
            unsafe { client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, buffer_ms as i64 * 10_000, 0, &w.Format, None) }
                .with_context(|| format!("Windows does not accept {} Hz, {} channels", fmt.rate, fmt.channels))?;
            (client, map, bits, bits)
        } else {
            // Every candidate carries all valid bits, so each choice is lossless, except the
            // last two for 32 bits: HDMI and most DACs take 24 at most. 32-bit samples nearly
            // always come from lossy formats and DSD, which have no exact 32-bit form to keep.
            let candidates: &[(u16, u16)] = match fmt.bits {
                16 => &[(16, 16), (24, 24), (32, 24), (32, 32)],
                24 => &[(24, 24), (32, 24), (32, 32)],
                _ => &[(32, 32), (32, 24), (24, 24)],
            };
            let probe = activate(&dev).map_err(|e| explain(e, device))?;
            let mut refused = None;
            let found = layouts(&fmt.chmap, channels).into_iter().find_map(|(mask, map)| {
                candidates.iter().find_map(|(container, valid)| {
                    let w = wave(fmt.rate, map.len() as u16, mask, *container, *valid, KSDATAFORMAT_SUBTYPE_PCM);
                    match supports(&probe, &w) {
                        S_OK => Some((w, map.clone(), *container, *valid)),
                        e => {
                            if [AUDCLNT_E_DEVICE_IN_USE, AUDCLNT_E_EXCLUSIVE_MODE_NOT_ALLOWED].contains(&e) {
                                refused = Some(e);
                            }
                            None
                        }
                    }
                })
            });
            drop(probe);
            let Some((w, map, container, valid)) = found else {
                if let Some(e) = refused {
                    return Err(explain(e.into(), device));
                }
                bail!("{device} does not accept {} Hz, {} bit, {} channels", fmt.rate, fmt.bits, fmt.channels);
            };
            (open_exclusive(&dev, &w, buffer_ms).map_err(|e| explain(e, device))?, map, container, valid)
        };
        let (frames, render) = unsafe { (client.GetBufferSize()?, client.GetService::<IAudioRenderClient>()?) };
        let sample_format = SampleFormat { container, valid, shared };
        Ok(DeviceOut { client, render, fmt: fmt.clone(), sample_format, map, frames, running: false, buf: Vec::new() })
    }

    fn set_running(&mut self, on: bool) -> windows::core::Result<()> {
        if on != self.running {
            unsafe { if on { self.client.Start()? } else { self.client.Stop()? } }
            self.running = on;
        }
        Ok(())
    }

    pub fn write(&mut self, samples: &[i32]) -> Result<()> {
        let container = self.sample_format.container;
        pack(samples, self.fmt.channels as usize, &self.map, container, &mut self.buf);
        let frame_bytes = self.map.len() * container as usize / 8;
        let mut off = 0;
        let mut moved = Instant::now();
        while off < self.buf.len() {
            let free = self.frames - unsafe { self.client.GetCurrentPadding()? };
            let n = free.min(((self.buf.len() - off) / frame_bytes) as u32);
            if n == 0 {
                // Playback starts once the buffer is full, so it doesn't run dry at once.
                self.set_running(true)?;
                if moved.elapsed() > STALLED {
                    bail!("the audio device stopped taking samples");
                }
                std::thread::sleep(Duration::from_millis(5));
                continue;
            }
            let bytes = n as usize * frame_bytes;
            unsafe {
                let to = self.render.GetBuffer(n)?;
                std::ptr::copy_nonoverlapping(self.buf[off..].as_ptr(), to, bytes);
                self.render.ReleaseBuffer(n, 0)?;
            }
            off += bytes;
            moved = Instant::now();
        }
        Ok(())
    }

    /// Seconds of audio queued in the device and not yet heard.
    pub fn delay_secs(&self) -> f64 {
        unsafe { self.client.GetCurrentPadding() }.map(|p| p as f64 / self.fmt.rate as f64).unwrap_or(0.0)
    }

    pub fn pause(&mut self, on: bool) {
        let _ = self.set_running(!on);
    }

    /// Discard queued audio (seek, stop, manual track change).
    pub fn flush(&mut self) {
        let _ = self.set_running(false);
        let _ = unsafe { self.client.Reset() };
    }

    /// Play out queued audio (end of playlist, format change).
    pub fn drain(&mut self) {
        if self.set_running(true).is_err() {
            return;
        }
        // An exclusive device that runs dry may repeat its last buffer, so silence follows the
        // audio and the stream is stopped inside it.
        let tail = if self.sample_format.shared { 0 } else { self.frames / 4 };
        let until = Instant::now() + Duration::from_secs_f64(self.frames as f64 / self.fmt.rate as f64 + 0.5);
        let queued = |s: &Self| unsafe { s.client.GetCurrentPadding() }.unwrap_or(0);
        while tail > 0 && self.frames - queued(self) < tail && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(5));
        }
        let silent = tail > 0
            && unsafe { self.render.GetBuffer(tail).and_then(|_| self.render.ReleaseBuffer(tail, AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)) }.is_ok();
        let left = if silent { tail / 2 } else { 0 };
        while queued(self) > left && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(5));
        }
        let _ = self.set_running(false);
    }
}

fn enumerator() -> Result<IMMDeviceEnumerator> {
    // Each thread that uses COM has to have called this; calling it again is harmless, and a
    // thread already set up another way (a GUI's) works as it is.
    let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }.context("list audio devices")
}

/// The name Windows shows for a device, e.g. "Speakers (Realtek Audio)".
fn name(dev: &IMMDevice) -> Option<String> {
    let v = unsafe { dev.OpenPropertyStore(STGM_READ).ok()?.GetValue(&PKEY_Device_FriendlyName).ok()? };
    Some(v.to_string()).filter(|n| !n.is_empty())
}

fn active(list: &IMMDeviceEnumerator) -> Result<Vec<IMMDevice>> {
    unsafe {
        let all = list.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE)?;
        Ok((0..all.GetCount()?).filter_map(|i| all.Item(i).ok()).collect())
    }
}

/// A device by the name Windows shows for it; "default" and the System output are the one
/// Windows plays through.
fn find(device: &str) -> Result<IMMDevice> {
    let list = enumerator()?;
    if device == "default" || device == crate::config::PIPEWIRE_DEVICE {
        return unsafe { list.GetDefaultAudioEndpoint(eRender, eMultimedia) }.context("no audio output device");
    }
    active(&list)?
        .into_iter()
        .find(|d| name(d).is_some_and(|n| n.eq_ignore_ascii_case(device)))
        .ok_or_else(|| anyhow!("no audio device named {device} (see barfoo devices)"))
}

/// The bitstreams a device says it takes, asked about on the carrier each one uses (spdif.rs).
fn accepted(dev: &IMMDevice) -> Vec<String> {
    let Ok(client) = activate(dev) else { return Vec::new() };
    [("ac3", 48000, 2), ("eac3", 192000, 2), ("dts", 48000, 2), ("dtshd", 192000, 8), ("truehd", 192000, 8)]
        .into_iter()
        .filter(|(codec, rate, ch)| bitstream_wave(codec, *rate, *ch).is_some_and(|w| supports(&client, &w) == S_OK))
        .map(|(codec, ..)| codec.to_string())
        .collect()
}

/// Compressed formats to send as a bitstream to `device`: what it accepts, unless
/// BARFOO_PASSTHROUGH=1 (everything) or =0 (nothing) overrides, or config turns it off.
pub fn passthrough_codecs(device: &str) -> Vec<String> {
    match std::env::var("BARFOO_PASSTHROUGH").ok().as_deref() {
        Some("1") => return ["ac3", "eac3", "dts", "dtshd", "truehd"].map(String::from).to_vec(),
        Some("0") => return Vec::new(),
        _ => {}
    }
    if !crate::config::PASSTHROUGH {
        return Vec::new();
    }
    find(device).map(|d| accepted(&d)).unwrap_or_default()
}

pub struct HdmiPort {
    pub codecs: Vec<String>,
    pub device: String,
    pub monitor: String,
    pub channels: u32,
    pub connected: bool,
    hdmi: bool,
}

/// The active outputs, HDMI/DP or not, with the channel count Windows mixes them at.
pub fn hdmi_ports() -> Vec<HdmiPort> {
    let Ok(devices) = enumerator().and_then(|l| active(&l)) else { return Vec::new() };
    let port = |d: &IMMDevice| {
        let device = name(d)?;
        let hdmi = unsafe {
            d.OpenPropertyStore(STGM_READ)
                .and_then(|p| p.GetValue(&PKEY_AudioEndpoint_FormFactor))
                .and_then(|v| PropVariantToUInt32(&v))
                .is_ok_and(|f| f == DigitalAudioDisplayDevice.0 as u32)
        };
        let channels = unsafe {
            activate(d).and_then(|c| c.GetMixFormat()).map_or(0, |f| {
                let n = (*f).nChannels;
                CoTaskMemFree(Some(f as *const _));
                n as u32
            })
        };
        let monitor = if hdmi { "HDMI/DisplayPort" } else { "output" }.to_string();
        Some(HdmiPort { codecs: accepted(d), device, monitor, channels, connected: true, hdmi })
    };
    let mut ports: Vec<HdmiPort> = devices.iter().filter_map(port).collect();
    ports.sort_by(|a, b| a.device.cmp(&b.device));
    ports
}

pub fn auto_device() -> Option<String> {
    hdmi_ports().into_iter().filter(|p| p.hdmi).max_by_key(|p| p.channels).map(|p| p.device)
}

#[cfg(test)]
mod tests {
    use super::{layouts, pack};

    #[test]
    fn layouts_keep_every_channel() {
        let some = |v: &[usize]| v.iter().map(|i| Some(*i)).collect::<Vec<_>>();
        let masks = |m: &[i32]| layouts(m, m.len()).iter().map(|l| l.0).collect::<Vec<_>>();
        assert_eq!(layouts(&[0, 1], 2)[0], (0x3, some(&[0, 1])));
        assert_eq!(masks(&[0, 1]), [0x3, 0x3f, 0x60f, 0x63f]);
        // Centre first, as AAC orders 5.0; then 5.1 with a silent LFE.
        let l = layouts(&[2, 0, 1, 4, 5], 5);
        assert_eq!(l[0], (0x37, some(&[1, 2, 0, 3, 4])));
        assert_eq!(l[1], (0x3f, vec![Some(1), Some(2), Some(0), None, Some(3), Some(4)]));
        // Side surrounds on a device that calls them back.
        assert_eq!(layouts(&[0, 1, 2, 3, 9, 10], 6)[1], (0x3f, some(&[0, 1, 2, 3, 4, 5])));
        // 7.1 fits nothing smaller, and mono goes to both fronts.
        assert_eq!(masks(&[0, 1, 2, 3, 4, 5, 9, 10]), [0x63f]);
        assert_eq!(layouts(&[2], 1)[1], (0x3, vec![Some(0), Some(0)]));
        // Layouts the mask can't describe stay as they are.
        assert_eq!(layouts(&[0, 40], 2), [(0, some(&[0, 1]))]);
        assert_eq!(layouts(&[], 2), [(0, some(&[0, 1]))]);
    }

    #[test]
    fn packing_keeps_every_valid_bit() {
        let mut b = Vec::new();
        let map = [Some(1), None, Some(0)];
        pack(&[0x1234_0000, -0x1235_0000], 2, &map, 16, &mut b);
        assert_eq!(b, [0xcb, 0xed, 0, 0, 0x34, 0x12]);
        pack(&[0x1234_5600, 0x0102_0300], 2, &map, 24, &mut b);
        assert_eq!(b, [0x03, 0x02, 0x01, 0, 0, 0, 0x56, 0x34, 0x12]);
        pack(&[0x1234_5678], 1, &[Some(0)], 32, &mut b);
        assert_eq!(b, [0x78, 0x56, 0x34, 0x12]);
    }
}
