//! Exclusive ALSA output. No resampling, no mixing, no volume: samples reach the device unchanged.
//! The System output goes through here too, to ALSA's `pipewire` device, where PipeWire converts
//! the samples as the sink needs.

use crate::decode::PcmFormat;
use alsa::pcm::{Access, Chmap, ChmapPosition, Format, HwParams, PCM};
use alsa::{Direction, ValueOr};
use anyhow::{anyhow, Context, Result};

pub struct DeviceOut {
    pcm: PCM,
    pub fmt: PcmFormat,
    pub sample_format: Format,
    /// For each device channel, the source channel feeding it (None = silence).
    perm: Option<Vec<Option<usize>>>,
    buf: Vec<u8>,
    can_pause: bool,
}

fn position(av: i32) -> ChmapPosition {
    use ChmapPosition::*;
    match av {
        0 => FL,
        1 => FR,
        2 => FC,
        3 => LFE,
        4 => RL,
        5 => RR,
        6 => FLC,
        7 => FRC,
        8 => RC,
        9 => SL,
        10 => SR,
        11 => TC,
        12 => TFL,
        13 => TFC,
        14 => TFR,
        15 => TRL,
        16 => TRC,
        17 => TRR,
        _ => Unknown,
    }
}

impl DeviceOut {
    pub fn open(device: &str, fmt: &PcmFormat, buffer_ms: u32) -> Result<Self> {
        let name = if fmt.spdif.is_some() { non_audio_device(device, fmt.rate)? } else { device.to_string() };
        let pcm = PCM::new(&name, Direction::Playback, false).with_context(|| format!("open ALSA device {name}"))?;
        let (sample_format, can_pause) = {
            let hwp = HwParams::any(&pcm)?;
            hwp.set_rate_resample(false)?;
            hwp.set_access(Access::RWInterleaved)?;
            hwp.set_channels(fmt.channels as u32)
                .map_err(|_| anyhow!("{device} does not accept {} channels", fmt.channels))?;
            hwp.set_rate(fmt.rate, ValueOr::Nearest)
                .map_err(|_| anyhow!("{device} does not accept {} Hz", fmt.rate))?;
            // Every candidate carries all valid bits, so each choice is lossless, except the last
            // two for 32 bits: many DACs take 24 at most, and 32-bit samples nearly always come
            // from lossy formats, which have no exact 32-bit form to keep.
            let candidates: &[Format] = match fmt.bits {
                16 => &[Format::S16LE, Format::S243LE, Format::S24LE, Format::S32LE],
                24 => &[Format::S243LE, Format::S24LE, Format::S32LE],
                _ => &[Format::S32LE, Format::S243LE, Format::S24LE],
            };
            let sf = *candidates
                .iter()
                .find(|f| hwp.test_format(**f).is_ok())
                .ok_or_else(|| anyhow!("{device} has no sample format for {} bit", fmt.bits))?;
            hwp.set_format(sf)?;
            hwp.set_buffer_time_near(buffer_ms * 1000, ValueOr::Nearest)?;
            pcm.hw_params(&hwp)?;
            let got = hwp.get_rate()?;
            if got != fmt.rate {
                return Err(anyhow!("{device} gave {got} Hz instead of {} Hz", fmt.rate));
            }
            (sf, hwp.can_pause())
        };

        // Channel order: ask the device to adopt ours; otherwise permute to its map.
        let want: Vec<ChmapPosition> = fmt.chmap.iter().map(|c| position(*c)).collect();
        let mut perm = None;
        // Channels that name no speaker go out in the order they have.
        let named = !want.contains(&ChmapPosition::Unknown);
        if fmt.channels > 2 && fmt.spdif.is_none() && named && pcm.set_chmap(&Chmap::from(&want[..])).is_err() {
            if let Ok(dev) = pcm.get_chmap() {
                let dev: Vec<ChmapPosition> = (&dev).into();
                // Speakers above aren't to be left out, nor to be mistaken for others.
                let above = [ChmapPosition::TFL, ChmapPosition::TFR, ChmapPosition::TRL, ChmapPosition::TRR];
                if !dev.contains(&ChmapPosition::Unknown) && above.iter().any(|p| want.contains(p) && !dev.contains(p)) {
                    return Err(anyhow!("{device} has no height speakers: choose another layout for Dolby Atmos in Settings > Outputs"));
                }
                let find = |p: ChmapPosition| want.iter().position(|w| *w == p);
                let map: Vec<Option<usize>> = dev
                    .iter()
                    .map(|p| {
                        find(*p).or_else(|| match p {
                            ChmapPosition::RL => find(ChmapPosition::SL),
                            ChmapPosition::RR => find(ChmapPosition::SR),
                            ChmapPosition::SL => find(ChmapPosition::RL),
                            ChmapPosition::SR => find(ChmapPosition::RR),
                            _ => None,
                        })
                    })
                    .collect();
                if map.len() == want.len() && !map.iter().enumerate().all(|(i, m)| *m == Some(i)) {
                    perm = Some(map);
                }
            }
        }
        pcm.prepare()?;
        Ok(DeviceOut { pcm, fmt: fmt.clone(), sample_format, perm, buf: Vec::new(), can_pause })
    }

    pub fn write(&mut self, samples: &[i32]) -> Result<()> {
        let ch = self.fmt.channels as usize;
        self.buf.clear();
        let sf = self.sample_format;
        let buf = &mut self.buf;
        let mut put = |v: i32| match sf {
            Format::S16LE => buf.extend_from_slice(&((v >> 16) as i16).to_le_bytes()),
            Format::S243LE => buf.extend_from_slice(&(v >> 8).to_le_bytes()[..3]),
            Format::S24LE => buf.extend_from_slice(&(v >> 8).to_le_bytes()),
            _ => buf.extend_from_slice(&v.to_le_bytes()),
        };
        match &self.perm {
            None => samples.iter().for_each(|v| put(*v)),
            Some(p) => {
                for frame in samples.chunks_exact(ch) {
                    for src in p {
                        put(src.map(|s| frame[s]).unwrap_or(0));
                    }
                }
            }
        }
        let frame_bytes = self.buf.len() / (samples.len() / ch).max(1);
        let io = self.pcm.io_bytes();
        let mut off = 0;
        while off < self.buf.len() {
            match io.writei(&self.buf[off..]) {
                Ok(frames) => off += frames * frame_bytes,
                Err(e) => self.pcm.try_recover(e, true)?,
            }
        }
        Ok(())
    }

    /// Seconds of audio queued in the device and not yet heard.
    pub fn delay_secs(&self) -> f64 {
        self.pcm.delay().map(|d| d.max(0) as f64 / self.fmt.rate as f64).unwrap_or(0.0)
    }

    pub fn pause(&mut self, on: bool) {
        if self.can_pause && self.pcm.pause(on).is_ok() {
            return;
        }
        if on {
            let _ = self.pcm.drop();
        } else {
            let _ = self.pcm.prepare();
        }
    }

    /// Discard queued audio (seek, stop, manual track change).
    pub fn flush(&mut self) {
        let _ = self.pcm.drop();
        let _ = self.pcm.prepare();
    }

    /// Play out queued audio (end of playlist, format change).
    pub fn drain(&mut self) {
        let _ = self.pcm.drain();
    }
}

/// The `hdmi:` form of a `hw:C,D` device with the IEC 958 channel status set to non-audio,
/// which is what tells the receiver to treat the samples as a compressed bitstream.
fn non_audio_device(device: &str, rate: u32) -> Result<String> {
    let port = hdmi_ports()
        .into_iter()
        .find(|p| p.device == device)
        .ok_or_else(|| anyhow!("passthrough needs an HDMI hw: device, not {device}"))?;
    let aes3 = match rate {
        44100 => 0x00,
        48000 => 0x02,
        32000 => 0x03,
        88200 => 0x08,
        96000 => 0x0a,
        176400 => 0x0c,
        _ => 0x0e,
    };
    Ok(format!("hdmi:CARD={},DEV={},AES0=0x06,AES1=0x82,AES2=0x00,AES3={aes3:#04x}", port.card, port.index))
}

/// Compressed formats to send as a bitstream to `device`: what its sink advertises, unless
/// BARFOO_PASSTHROUGH=1 (everything) or =0 (nothing) overrides, or config turns it off.
pub fn passthrough_codecs(device: &str) -> Vec<String> {
    let all = || ["ac3", "eac3", "dts", "dtshd", "truehd"].map(String::from).to_vec();
    match std::env::var("BARFOO_PASSTHROUGH").ok().as_deref() {
        Some("1") => return all(),
        Some("0") => return Vec::new(),
        _ => {}
    }
    if !crate::config::PASSTHROUGH {
        return Vec::new();
    }
    hdmi_ports().into_iter().find(|p| p.device == device).map(|p| p.codecs).unwrap_or_default()
}

pub struct HdmiPort {
    pub card: u32,
    /// Position among the card's HDMI outputs (the DEV= number of ALSA's `hdmi:` devices).
    pub index: usize,
    /// Compressed formats the sink's ELD advertises.
    pub codecs: Vec<String>,
    pub device: String,
    pub monitor: String,
    pub channels: u32,
    pub connected: bool,
}

/// HDMI/DP outputs with what the connected sink advertises in its ELD.
pub fn hdmi_ports() -> Vec<HdmiPort> {
    let mut ports = Vec::new();
    let Ok(cards) = std::fs::read_dir("/proc/asound") else { return ports };
    for card in cards.flatten() {
        let name = card.file_name().to_string_lossy().into_owned();
        let Some(card_no) = name.strip_prefix("card").and_then(|n| n.parse::<u32>().ok()) else { continue };
        let Ok(entries) = std::fs::read_dir(card.path()) else { continue };
        let names: Vec<String> = entries.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        let mut pcms: Vec<u32> = names
            .iter()
            .filter_map(|n| n.strip_prefix("pcm")?.strip_suffix('p')?.parse().ok())
            // A card can have analog outputs too, which have no ELD.
            .filter(|n| {
                let info = std::fs::read_to_string(card.path().join(format!("pcm{n}p/info"))).unwrap_or_default();
                info.lines().any(|l| l.starts_with("id:") && l.contains("HDMI"))
            })
            .collect();
        pcms.sort();
        let mut elds: Vec<&String> = names.iter().filter(|n| n.starts_with("eld#")).collect();
        elds.sort();
        for (index, (eld, dev)) in elds.iter().zip(pcms).enumerate() {
            let text = std::fs::read_to_string(card.path().join(eld)).unwrap_or_default();
            let field = |k: &str| {
                text.lines()
                    .find(|l| l.starts_with(k))
                    .map(|l| l[k.len()..].trim().to_string())
                    .unwrap_or_default()
            };
            let channels = text
                .lines()
                .filter(|l| l.contains("_channels"))
                .filter_map(|l| l.split_whitespace().last()?.parse::<u32>().ok())
                .max()
                .unwrap_or(0);
            let codecs = text
                .lines()
                .filter(|l| l.contains("_coding_type"))
                .filter_map(|l| {
                    let code = l.split("[0x").nth(1)?.split(']').next()?;
                    Some(match u32::from_str_radix(code, 16).ok()? {
                        0x2 => "ac3",
                        0x7 => "dts",
                        0xa => "eac3",
                        0xb => "dtshd",
                        0xc => "truehd",
                        _ => return None,
                    })
                })
                .map(String::from)
                .collect();
            ports.push(HdmiPort {
                card: card_no,
                index,
                codecs,
                device: format!("hw:{card_no},{dev}"),
                monitor: field("monitor_name"),
                channels,
                connected: field("eld_valid") == "1",
            });
        }
    }
    ports.sort_by(|a, b| a.device.cmp(&b.device));
    ports
}

pub fn auto_device() -> Option<String> {
    hdmi_ports()
        .into_iter()
        .filter(|p| p.connected)
        .max_by_key(|p| p.channels)
        .map(|p| p.device)
}
