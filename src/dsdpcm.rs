//! DSD to PCM: FFmpeg's conversion to 32-bit float at an eighth of the rate, then SoX's resampler. Each
//! channel has its own of both, so that they can be converted on several threads.

use crate::decode::Resampler;
use crate::spread::spread;
use anyhow::{anyhow, Context, Result};
use ffmpeg_next as ff;
use ff::format::sample::{Sample, Type};
use std::ops::Range;

/// How a packet of DSD is laid out: bytes of eight samples.
#[derive(Clone, Copy)]
pub struct Layout {
    /// The first sample is in a byte's lowest bit.
    pub lsb: bool,
    /// All of a channel's bytes together, not a byte from each channel in turn.
    pub planar: bool,
}

impl Layout {
    /// As the discs, WavPack and barfoo's DST decoder have it.
    pub const PLAIN: Layout = Layout { lsb: false, planar: false };

    /// That of one of FFmpeg's codecs, when it is DSD.
    pub fn of(id: ff::codec::Id) -> Option<Layout> {
        use ff::codec::Id;
        Some(match id {
            Id::DSD_MSBF => Layout { lsb: false, planar: false },
            Id::DSD_LSBF => Layout { lsb: true, planar: false },
            Id::DSD_MSBF_PLANAR => Layout { lsb: false, planar: true },
            Id::DSD_LSBF_PLANAR => Layout { lsb: true, planar: true },
            _ => return None,
        })
    }
}

struct Channel {
    dec: ff::decoder::Audio,
    frame: ff::frame::Audio,
    /// None: the float samples are at the rate wanted.
    resampler: Option<Resampler>,
    bytes: Vec<u8>,
    out: Vec<i32>,
}

pub struct DsdPcm {
    layout: Layout,
    /// Bytes a second from each channel.
    pub rate: u32,
    pub out_rate: u32,
    channels: Vec<Channel>,
    /// One for each thread.
    workers: Vec<()>,
    /// Packets to convert.
    pub packets: Vec<Vec<u8>>,
}

impl DsdPcm {
    pub fn new(layout: Layout, channels: usize, rate: u32, out_rate: u32, gain: f64) -> Result<Self> {
        let mono = ff::ChannelLayout::default(1);
        let id = if layout.lsb { ff::codec::Id::DSD_LSBF } else { ff::codec::Id::DSD_MSBF };
        let codec = ff::decoder::find(id).context("FFmpeg lacks a DSD decoder")?;
        let mut like = ff::frame::Audio::empty();
        like.set_format(Sample::F32(Type::Planar));
        like.set_channel_layout(mono);
        like.set_rate(rate);
        let channel = || -> Result<Channel> {
            let mut ctx = ff::codec::context::Context::new_with_codec(codec);
            // SAFETY: the context is allocated and not opened yet; the frame has its format set.
            let resampler = unsafe {
                let p = ctx.as_mut_ptr();
                (*p).sample_rate = rate as i32;
                ff::ffi::av_channel_layout_default(&mut (*p).ch_layout, 1);
                if out_rate == rate { None } else { Some(Resampler::new(like.as_ptr(), out_rate, gain, false)?) }
            };
            Ok(Channel { dec: ctx.decoder().audio()?, frame: ff::frame::Audio::empty(), resampler, bytes: Vec::new(), out: Vec::new() })
        };
        let channels = (0..channels).map(|_| channel()).collect::<Result<Vec<_>>>()?;
        if channels.is_empty() || rate == 0 {
            return Err(anyhow!("DSD without channels or a rate"));
        }
        Ok(DsdPcm { layout, rate, out_rate, channels, workers: vec![()], packets: Vec::new() })
    }

    /// Use this many threads.
    pub fn spread(&mut self, threads: usize) {
        self.workers.resize(threads.max(1), ());
    }

    pub fn channels(&self) -> usize {
        self.channels.len()
    }

    /// Whether there are several.
    pub fn is_spread(&self) -> bool {
        self.workers.len() > 1
    }

    /// Of all channels together.
    pub fn bytes_per_second(&self) -> f64 {
        self.rate as f64 * self.channels.len() as f64
    }

    /// How many bytes it is best to convert at once: the more, the less often threads start.
    pub fn at_once(&self) -> usize {
        if self.workers.len() > 1 { self.rate as usize * self.channels() / 10 } else { 1 }
    }

    /// Start afresh, after a seek.
    pub fn reset(&mut self) -> Result<()> {
        self.packets.clear();
        for c in &mut self.channels {
            c.dec.flush();
            if let Some(r) = c.resampler.as_mut() {
                // SAFETY: it was set up in `new`.
                unsafe { r.reset()? };
            }
        }
        Ok(())
    }

    /// `packets` as interleaved samples, left-justified.
    pub fn convert(&mut self) -> Vec<i32> {
        let (n, threads, layout, packets) = (self.channels.len(), self.workers.len(), self.layout, std::mem::take(&mut self.packets));
        let len: usize = packets.iter().map(|p| p.len() / n).sum();
        // Six channels on four threads would leave two of them idle half the time. So the stretch is cut
        // into parts, and each round has as many channels as there are threads, going round them all: every
        // channel gets its parts in order, and no channel is in one round twice.
        let parts = if n > threads { threads / common(n, threads) } else { 1 };
        for round in 0..(n * parts).div_ceil(threads) {
            let first = round * threads;
            let part_of = |c: usize| (first..(first + threads).min(n * parts)).find(|t| t % n == c).map(|t| t / n);
            let turn: Vec<_> = self.channels.iter_mut().enumerate().filter_map(|(c, channel)| Some((c, channel, part_of(c)?))).collect();
            spread(&mut self.workers, turn.into_iter(), |_, (c, channel, part)| {
                channel.convert(&packets, layout, c, n, len * part / parts..len * (part + 1) / parts);
            });
        }
        self.interleaved()
    }

    /// What the resamplers still hold, at the end.
    pub fn rest(&mut self) -> Vec<i32> {
        spread(&mut self.workers, self.channels.iter_mut(), |_, c| {
            if let Some(r) = c.resampler.as_mut() {
                // SAFETY: a null frame asks for the rest.
                c.out.extend(unsafe { r.run(std::ptr::null()) });
            }
        });
        self.interleaved()
    }

    fn interleaved(&mut self) -> Vec<i32> {
        let n = self.channels.len();
        let frames = self.channels.iter().map(|c| c.out.len()).min().unwrap_or(0);
        let mut all = vec![0; frames * n];
        if frames == 0 {
            // The resamplers may give nothing at first.
            return all;
        }
        for (c, channel) in self.channels.iter_mut().enumerate() {
            for (to, v) in all[c..].iter_mut().step_by(n).zip(&channel.out) {
                *to = *v;
            }
            channel.out.clear();
        }
        all
    }
}

/// The greatest common divisor.
fn common(a: usize, b: usize) -> usize {
    if b == 0 { a } else { common(b, a % b) }
}

impl Channel {
    /// Converts channel `c` of the `n` in these packets onto the end of `out`: those of its bytes that are
    /// in `part`.
    fn convert(&mut self, packets: &[Vec<u8>], layout: Layout, c: usize, n: usize, part: Range<usize>) {
        let mut start = 0;
        for packet in packets {
            let len = packet.len() / n;
            let (from, to) = (part.start.clamp(start, start + len) - start, part.end.clamp(start, start + len) - start);
            start += len;
            if from == to {
                continue;
            }
            self.bytes.clear();
            if layout.planar {
                self.bytes.extend_from_slice(&packet[c * len..][from..to]);
            } else {
                self.bytes.extend(packet[from * n + c..].iter().step_by(n).take(to - from));
            }
            self.convert_bytes();
        }
    }

    fn convert_bytes(&mut self) {
        let len = self.bytes.len();
        let sent = self.dec.send_packet(&ff::Packet::copy(&self.bytes));
        if sent.is_err() || self.dec.receive_frame(&mut self.frame).is_err() {
            // Only for want of memory. All channels must stay together.
            self.frame = ff::frame::Audio::new(Sample::F32(Type::Planar), len, ff::ChannelLayout::default(1));
            self.frame.set_rate(self.dec.rate());
            self.frame.data_mut(0).fill(0);
        }
        match self.resampler.as_mut() {
            // SAFETY: the frame is one of the format that the resampler was made for.
            Some(r) => self.out.extend(unsafe { r.run(self.frame.as_ptr()) }),
            None => self.out.extend(self.frame.plane::<f32>(0).iter().map(|v| (*v as f64 * 2147483648.0) as i32)),
        }
    }
}
