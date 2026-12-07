use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result};
use ogg::PacketWriteEndInfo::{EndPage, EndStream, NormalPacket};
use ogg::PacketWriter;

pub const INPUT_RATE: u32 = 16_000;
pub const OPUS_RATE: u32 = 48_000;

const FRAME_SAMPLES_PER_CH: usize = 960; // 20 ms @ 48 kHz
const UPSAMPLE_FACTOR: usize = 3; // 48_000 / 16_000
const PACKETS_PER_PAGE: u64 = 50; // 1 second @ 20 ms/packet
const OGG_SERIAL: u32 = 0x5A46_4352; // "ZFCR"

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AudioFinishStats {
    pub duration: Duration,
    pub bytes: u64,
}

pub struct StereoOggWriter {
    writer: PacketWriter<'static, BufWriter<File>>,
    encoder: opus::Encoder,
    stereo: bool,
    pre_skip: usize,
    pcm_buf: Vec<f32>,
    packet_buf: Vec<u8>,
    prev_left: f32,
    prev_right: f32,
    total_input_samples: u64,
    total_48k_samples_per_ch: u64,
    packet_count: u64,
    bytes_written: u64,
}

impl StereoOggWriter {
    pub fn create(path: &Path, stereo: bool) -> Result<Self> {
        let file = File::create(path)
            .with_context(|| format!("failed to create audio file {}", path.display()))?;
        let buf_writer = BufWriter::new(file);

        let channels = if stereo {
            opus::Channels::Stereo
        } else {
            opus::Channels::Mono
        };
        let mut encoder = opus::Encoder::new(OPUS_RATE, channels, opus::Application::Voip)
            .context("failed to create Opus encoder")?;
        let bitrate = if stereo { 48_000 } else { 32_000 };
        encoder
            .set_bitrate(opus::Bitrate::Bits(bitrate))
            .context("failed to set Opus bitrate")?;
        let pre_skip = encoder
            .get_lookahead()
            .context("failed to query Opus lookahead")?
            .max(0) as usize;

        let mut writer = PacketWriter::new(buf_writer);
        let head = opus_head(if stereo { 2 } else { 1 }, pre_skip as u16);
        let tags = opus_tags();
        let header_bytes = (head.len() + tags.len()) as u64;

        writer
            .write_packet(head, OGG_SERIAL, EndPage, 0)
            .context("failed to write OpusHead")?;
        writer
            .write_packet(tags, OGG_SERIAL, EndPage, 0)
            .context("failed to write OpusTags")?;
        writer
            .inner_mut()
            .flush()
            .context("failed to flush OGG headers")?;

        let frame_floats = FRAME_SAMPLES_PER_CH * if stereo { 2 } else { 1 };
        Ok(Self {
            writer,
            encoder,
            stereo,
            pre_skip,
            pcm_buf: Vec::with_capacity(frame_floats * 2),
            packet_buf: vec![0u8; 4000],
            prev_left: 0.0,
            prev_right: 0.0,
            total_input_samples: 0,
            total_48k_samples_per_ch: 0,
            packet_count: 0,
            bytes_written: header_bytes,
        })
    }

    pub fn push_16k(&mut self, left: &[i16], right: &[i16]) -> Result<()> {
        let len = left.len().max(right.len());
        if len == 0 {
            return Ok(());
        }

        self.total_input_samples += len as u64;
        self.total_48k_samples_per_ch += (len * UPSAMPLE_FACTOR) as u64;

        for i in 0..len {
            let l = left.get(i).copied().unwrap_or(0) as f32 / 32768.0;
            let r = right.get(i).copied().unwrap_or(0) as f32 / 32768.0;

            let dl = l - self.prev_left;
            let dr = r - self.prev_right;

            for step in 1..=UPSAMPLE_FACTOR {
                let t = step as f32 / UPSAMPLE_FACTOR as f32;
                let ul = self.prev_left + dl * t;
                let ur = self.prev_right + dr * t;
                if self.stereo {
                    self.pcm_buf.push(ul);
                    self.pcm_buf.push(ur);
                } else {
                    self.pcm_buf.push((ul + ur) * 0.5);
                }
            }

            self.prev_left = l;
            self.prev_right = r;
        }

        let frame_floats = self.frame_floats();
        while self.pcm_buf.len() >= frame_floats {
            let written = self
                .encoder
                .encode_float(&self.pcm_buf[..frame_floats], &mut self.packet_buf)
                .context("Opus encode_float failed")?;
            self.pcm_buf.drain(..frame_floats);

            self.packet_count += 1;
            let granule = self.packet_count * FRAME_SAMPLES_PER_CH as u64;
            let flush_page = self.packet_count.is_multiple_of(PACKETS_PER_PAGE);
            let end = if flush_page { EndPage } else { NormalPacket };

            self.writer
                .write_packet(
                    self.packet_buf[..written].to_vec(),
                    OGG_SERIAL,
                    end,
                    granule,
                )
                .context("failed to write OGG/Opus packet")?;
            self.bytes_written += written as u64;

            if flush_page {
                self.writer
                    .inner_mut()
                    .flush()
                    .context("failed to flush OGG page")?;
            }
        }

        Ok(())
    }

    pub fn duration(&self) -> Duration {
        let nanos =
            (self.total_input_samples as u128 * 1_000_000_000) / u128::from(INPUT_RATE);
        Duration::from_nanos(nanos as u64)
    }

    pub fn bytes_written(&self) -> u64 {
        self.bytes_written
    }

    pub fn finish(mut self) -> Result<AudioFinishStats> {
        let channels = if self.stereo { 2 } else { 1 };
        let frame_floats = self.frame_floats();

        // Append encoder lookahead silence so all real audio is flushed.
        let lookahead_floats = self.pre_skip * channels;
        self.pcm_buf
            .resize(self.pcm_buf.len() + lookahead_floats, 0.0);

        let total_frames = self.pcm_buf.len().div_ceil(frame_floats).max(1);
        let final_granule = self.pre_skip as u64 + self.total_48k_samples_per_ch;

        for idx in 0..total_frames {
            let start = idx * frame_floats;
            let mut frame = vec![0.0f32; frame_floats];
            if start < self.pcm_buf.len() {
                let end = (start + frame_floats).min(self.pcm_buf.len());
                frame[..end - start].copy_from_slice(&self.pcm_buf[start..end]);
            }

            let written = self
                .encoder
                .encode_float(&frame, &mut self.packet_buf)
                .context("Opus encode_float failed during finish")?;

            self.packet_count += 1;
            let is_last = idx + 1 == total_frames;
            let granule = if is_last {
                final_granule
            } else {
                self.packet_count * FRAME_SAMPLES_PER_CH as u64
            };
            let end = if is_last { EndStream } else { NormalPacket };

            self.writer
                .write_packet(
                    self.packet_buf[..written].to_vec(),
                    OGG_SERIAL,
                    end,
                    granule,
                )
                .context("failed to write final OGG/Opus packet")?;
            self.bytes_written += written as u64;
        }

        let duration = self.duration();
        let mut file = self.writer.into_inner();
        file.flush().context("failed to flush final audio file")?;
        let bytes = file
            .get_ref()
            .metadata()
            .context("failed to stat finished audio file")?
            .len();

        Ok(AudioFinishStats { duration, bytes })
    }

    fn frame_floats(&self) -> usize {
        FRAME_SAMPLES_PER_CH * if self.stereo { 2 } else { 1 }
    }
}

fn opus_head(channels: u8, pre_skip: u16) -> Vec<u8> {
    let mut head = Vec::with_capacity(19);
    head.extend_from_slice(b"OpusHead");
    head.push(1); // version
    head.push(channels);
    head.extend_from_slice(&pre_skip.to_le_bytes());
    head.extend_from_slice(&OPUS_RATE.to_le_bytes());
    head.extend_from_slice(&0i16.to_le_bytes()); // output gain
    head.push(0); // channel mapping family 0
    head
}

fn opus_tags() -> Vec<u8> {
    let vendor = b"ZapFast";
    let mut tags = Vec::with_capacity(20 + vendor.len());
    tags.extend_from_slice(b"OpusTags");
    tags.extend_from_slice(&(vendor.len() as u32).to_le_bytes());
    tags.extend_from_slice(vendor);
    tags.extend_from_slice(&0u32.to_le_bytes()); // 0 user comments
    tags
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_ogg_path(name: &str) -> std::path::PathBuf {
        let mut path = std::env::temp_dir();
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        path.push(format!("zapfast_test_{name}_{unique}.ogg"));
        path
    }

    fn sine_wave(len: usize, freq_hz: f32) -> Vec<i16> {
        (0..len)
            .map(|i| {
                let t = i as f32 / INPUT_RATE as f32;
                ((2.0 * std::f32::consts::PI * freq_hz * t).sin() * 16_000.0) as i16
            })
            .collect()
    }

    #[test]
    fn stereo_roundtrip_decodable_with_accurate_duration() {
        let path = temp_ogg_path("stereo");
        let mut writer = StereoOggWriter::create(&path, true).unwrap();

        let left = sine_wave(INPUT_RATE as usize, 440.0);
        let right = sine_wave(INPUT_RATE as usize, 880.0);
        writer.push_16k(&left, &right).unwrap();
        assert_eq!(writer.duration(), Duration::from_secs(1));

        let stats = writer.finish().unwrap();
        assert_eq!(stats.duration, Duration::from_secs(1));
        assert!(stats.bytes > 0);

        let bytes = std::fs::read(&path).unwrap();
        let decoded = crate::voice::decode(&bytes).unwrap();
        assert!(!decoded.is_empty());
        assert!(decoded.iter().any(|&s| s.abs() > 0.01));

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn unequal_channel_lengths_pad_without_panic() {
        let path = temp_ogg_path("unequal");
        let mut writer = StereoOggWriter::create(&path, true).unwrap();

        let left = sine_wave(1600, 440.0);
        let right = sine_wave(400, 660.0);
        writer.push_16k(&left, &right).unwrap();
        writer.push_16k(&right, &left).unwrap();

        let stats = writer.finish().unwrap();
        assert_eq!(stats.duration, Duration::from_millis(200));
        assert!(stats.bytes > 0);

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn mono_mode_roundtrips_cleanly() {
        let path = temp_ogg_path("mono");
        let mut writer = StereoOggWriter::create(&path, false).unwrap();

        let left = sine_wave(INPUT_RATE as usize / 2, 523.25);
        let right = sine_wave(INPUT_RATE as usize / 2, 523.25);
        writer.push_16k(&left, &right).unwrap();

        let stats = writer.finish().unwrap();
        assert_eq!(stats.duration, Duration::from_millis(500));

        let bytes = std::fs::read(&path).unwrap();
        let decoded = crate::voice::decode(&bytes).unwrap();
        assert!(!decoded.is_empty());
        assert!(decoded.iter().any(|&s| s.abs() > 0.01));

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn crash_safe_page_flush_writes_oggs_before_finish() {
        let path = temp_ogg_path("crash_safe");
        let mut writer = StereoOggWriter::create(&path, true).unwrap();

        // Push 1.25 seconds (> 50 packets = 1.0s page flush threshold)
        let samples = sine_wave((INPUT_RATE as usize * 5) / 4, 440.0);
        writer.push_16k(&samples, &samples).unwrap();

        let on_disk = std::fs::read(&path).unwrap();
        let oggs_count = on_disk.windows(4).filter(|w| *w == b"OggS").count();
        // At least OpusHead, OpusTags, and the 1-second audio page
        assert!(oggs_count >= 3, "expected >= 3 OggS pages, got {oggs_count}");

        let _ = writer.finish().unwrap();
        let _ = std::fs::remove_file(&path);
    }
}
