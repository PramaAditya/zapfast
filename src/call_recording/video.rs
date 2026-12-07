use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use openh264::encoder::{
    BitRate, Encoder, EncoderConfig, FrameRate, IntraFramePeriod, Profile, RateControlMode,
};
use openh264::formats::YUVSlices;

use super::compositor::FrameCompositor;

pub const RECORD_FPS: u32 = 15;

const FALLBACK_WINDOW: Duration = Duration::from_secs(6);
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VideoEncoderKind {
    AmfBgra,
    AmfNv12,
    Nvenc,
    Qsv,
    VideoToolbox,
    Vaapi,
    Libx264,
    OpenH264Fallback,
}

impl VideoEncoderKind {
    fn is_gpu(self) -> bool {
        matches!(
            self,
            Self::AmfBgra | Self::AmfNv12 | Self::Nvenc | Self::Qsv | Self::VideoToolbox | Self::Vaapi
        )
    }

    fn codec_name(self) -> &'static str {
        match self {
            Self::AmfBgra | Self::AmfNv12 => "h264_amf",
            Self::Nvenc => "h264_nvenc",
            Self::Qsv => "h264_qsv",
            Self::VideoToolbox => "h264_videotoolbox",
            Self::Vaapi => "h264_vaapi",
            Self::Libx264 | Self::OpenH264Fallback => "libx264",
        }
    }
}

fn new_ffmpeg_command() -> Command {
    let mut cmd = Command::new("ffmpeg");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

fn null_sink() -> &'static str {
    if cfg!(windows) { "NUL" } else { "/dev/null" }
}

fn probe_candidate(kind: VideoEncoderKind) -> bool {
    let mut cmd = new_ffmpeg_command();
    cmd.args([
        "-hide_banner",
        "-loglevel",
        "error",
        "-y",
        "-f",
        "lavfi",
        "-i",
        "color=c=black:s=256x256:r=15:d=0.15",
        "-frames:v",
        "2",
    ]);

    match kind {
        VideoEncoderKind::AmfBgra => {
            cmd.args([
                "-vf",
                "format=bgra",
                "-c:v",
                "h264_amf",
                "-usage",
                "webcam",
                "-quality",
                "speed",
                "-rc",
                "cqp",
                "-vbaq",
                "0",
                "-qp_i",
                "26",
                "-qp_p",
                "28",
            ]);
        }
        VideoEncoderKind::AmfNv12 => {
            cmd.args([
                "-vf",
                "format=nv12",
                "-c:v",
                "h264_amf",
                "-usage",
                "webcam",
                "-quality",
                "speed",
                "-rc",
                "cqp",
                "-vbaq",
                "0",
                "-qp_i",
                "26",
                "-qp_p",
                "28",
            ]);
        }
        VideoEncoderKind::Nvenc => {
            cmd.args([
                "-vf",
                "format=nv12",
                "-c:v",
                "h264_nvenc",
                "-preset",
                "p4",
                "-tune",
                "ll",
                "-rc",
                "vbr",
                "-cq",
                "26",
                "-b:v",
                "0",
            ]);
        }
        VideoEncoderKind::Qsv => {
            cmd.args([
                "-vf",
                "format=nv12",
                "-c:v",
                "h264_qsv",
                "-preset",
                "veryfast",
                "-global_quality",
                "26",
            ]);
        }
        VideoEncoderKind::VideoToolbox => {
            cmd.args([
                "-vf",
                "format=nv12",
                "-c:v",
                "h264_videotoolbox",
                "-q:v",
                "65",
            ]);
        }
        VideoEncoderKind::Vaapi => {
            cmd.args(["-vf", "format=nv12,hwupload", "-c:v", "h264_vaapi"]);
        }
        VideoEncoderKind::Libx264 => {
            cmd.args([
                "-vf",
                "format=yuv420p",
                "-c:v",
                "libx264",
                "-preset",
                "veryfast",
                "-tune",
                "zerolatency",
                "-crf",
                "26",
            ]);
        }
        VideoEncoderKind::OpenH264Fallback => return false,
    }

    cmd.args(["-f", "null", null_sink()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    cmd.status().is_ok_and(|s| s.success())
}

fn platform_candidates() -> &'static [VideoEncoderKind] {
    #[cfg(target_os = "windows")]
    {
        &[
            VideoEncoderKind::AmfBgra,
            VideoEncoderKind::AmfNv12,
            VideoEncoderKind::Nvenc,
            VideoEncoderKind::Qsv,
            VideoEncoderKind::Libx264,
        ]
    }
    #[cfg(target_os = "macos")]
    {
        &[VideoEncoderKind::VideoToolbox, VideoEncoderKind::Libx264]
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        &[
            VideoEncoderKind::Vaapi,
            VideoEncoderKind::Nvenc,
            VideoEncoderKind::Libx264,
        ]
    }
}

pub fn probe_video_encoder() -> VideoEncoderKind {
    static CACHED: OnceLock<VideoEncoderKind> = OnceLock::new();
    *CACHED.get_or_init(|| {
        let output = match new_ffmpeg_command()
            .args(["-hide_banner", "-encoders"])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
        {
            Ok(out) if out.status.success() => out,
            _ => {
                log::info!("[CALL_REC] ffmpeg unavailable; using pure-Rust openh264 fallback");
                return VideoEncoderKind::OpenH264Fallback;
            }
        };

        let list = String::from_utf8_lossy(&output.stdout);
        for &candidate in platform_candidates() {
            if list.contains(candidate.codec_name()) && probe_candidate(candidate) {
                log::info!("[CALL_REC] selected video encoder: {candidate:?}");
                return candidate;
            }
        }

        log::info!("[CALL_REC] no working ffmpeg H.264 encoder; using openh264 fallback");
        VideoEncoderKind::OpenH264Fallback
    })
}

pub fn build_ffmpeg_pipe_args(
    kind: VideoEncoderKind,
    width: u32,
    height: u32,
    fps: u32,
    out_tmp_mp4: &Path,
) -> Vec<String> {
    let fps_val = fps.max(1);
    let gop = (fps_val * 2).to_string();
    let mut args = vec![
        "-hide_banner".into(),
        "-loglevel".into(),
        "warning".into(),
        "-y".into(),
        "-f".into(),
        "rawvideo".into(),
        "-pix_fmt".into(),
        "bgra".into(),
        "-s".into(),
        format!("{width}x{height}"),
        "-r".into(),
        fps_val.to_string(),
        "-i".into(),
        "pipe:0".into(),
    ];

    match kind {
        VideoEncoderKind::AmfBgra => {
            args.extend([
                "-c:v".into(),
                "h264_amf".into(),
                "-usage".into(),
                "webcam".into(),
                "-quality".into(),
                "speed".into(),
                "-rc".into(),
                "cqp".into(),
                "-vbaq".into(),
                "0".into(),
                "-qp_i".into(),
                "26".into(),
                "-qp_p".into(),
                "28".into(),
                "-g".into(),
                gop,
            ]);
        }
        VideoEncoderKind::AmfNv12 => {
            args.extend([
                "-vf".into(),
                "format=nv12".into(),
                "-c:v".into(),
                "h264_amf".into(),
                "-usage".into(),
                "webcam".into(),
                "-quality".into(),
                "speed".into(),
                "-rc".into(),
                "cqp".into(),
                "-vbaq".into(),
                "0".into(),
                "-qp_i".into(),
                "26".into(),
                "-qp_p".into(),
                "28".into(),
                "-g".into(),
                gop,
            ]);
        }
        VideoEncoderKind::Nvenc => {
            args.extend([
                "-vf".into(),
                "format=nv12".into(),
                "-c:v".into(),
                "h264_nvenc".into(),
                "-preset".into(),
                "p4".into(),
                "-tune".into(),
                "ll".into(),
                "-rc".into(),
                "vbr".into(),
                "-cq".into(),
                "26".into(),
                "-b:v".into(),
                "0".into(),
                "-g".into(),
                gop,
            ]);
        }
        VideoEncoderKind::Qsv => {
            args.extend([
                "-vf".into(),
                "format=nv12".into(),
                "-c:v".into(),
                "h264_qsv".into(),
                "-preset".into(),
                "veryfast".into(),
                "-global_quality".into(),
                "26".into(),
                "-g".into(),
                gop,
            ]);
        }
        VideoEncoderKind::VideoToolbox => {
            args.extend([
                "-vf".into(),
                "format=nv12".into(),
                "-c:v".into(),
                "h264_videotoolbox".into(),
                "-q:v".into(),
                "65".into(),
                "-g".into(),
                gop,
            ]);
        }
        VideoEncoderKind::Vaapi => {
            args.extend([
                "-vf".into(),
                "format=nv12,hwupload".into(),
                "-c:v".into(),
                "h264_vaapi".into(),
                "-g".into(),
                gop,
            ]);
        }
        VideoEncoderKind::Libx264 | VideoEncoderKind::OpenH264Fallback => {
            args.extend([
                "-vf".into(),
                "format=yuv420p".into(),
                "-c:v".into(),
                "libx264".into(),
                "-preset".into(),
                "veryfast".into(),
                "-tune".into(),
                "zerolatency".into(),
                "-crf".into(),
                "26".into(),
                "-g".into(),
                gop,
            ]);
        }
    }

    args.extend([
        "-movflags".into(),
        "+frag_keyframe+empty_moov+default_base_moof".into(),
        "-f".into(),
        "mp4".into(),
        out_tmp_mp4.to_string_lossy().into_owned(),
    ]);
    args
}

struct OpenH264Mp4Writer {
    out_path: PathBuf,
    width: u32,
    height: u32,
    fps: u32,
    encoder: Encoder,
    yuv_buf: Vec<u8>,
    mp4_writer: Option<mp4::Mp4Writer<BufWriter<File>>>,
    frame_index: u64,
    bytes_written: u64,
}

impl OpenH264Mp4Writer {
    fn new(out_path: &Path, width: u32, height: u32, fps: u32) -> Result<Self> {
        let fps_val = fps.max(1);
        let config = EncoderConfig::new()
            .profile(Profile::Baseline)
            .bitrate(BitRate::from_bps(1_500_000))
            .rate_control_mode(RateControlMode::Bitrate)
            .max_frame_rate(FrameRate::from_hz(fps_val as f32))
            .intra_frame_period(IntraFramePeriod::from_num_frames(fps_val * 2))
            .skip_frames(false);
        let encoder = Encoder::with_api_config(openh264::OpenH264API::from_source(), config)
            .context("init openh264 encoder")?;

        Ok(Self {
            out_path: out_path.to_path_buf(),
            width,
            height,
            fps: fps_val,
            encoder,
            yuv_buf: Vec::new(),
            mp4_writer: None,
            frame_index: 0,
            bytes_written: 0,
        })
    }

    fn write_bgra_frame(&mut self, bgra: &[u8]) -> Result<()> {
        let w = self.width as usize;
        let h = self.height as usize;
        let expected = w * h * 4;
        if bgra.len() < expected {
            bail!(
                "BGRA frame too small: got {} bytes, expected {expected}",
                bgra.len()
            );
        }

        FrameCompositor::bgra_to_i420(bgra, self.width, self.height, &mut self.yuv_buf);
        let y_len = w * h;
        let uv_len = (w / 2) * (h / 2);
        let (y, uv) = self.yuv_buf.split_at(y_len);
        let (u, v) = uv.split_at(uv_len);
        let yuv = YUVSlices::new((y, u, v), (w, h), (w, w / 2, w / 2));

        if self.frame_index == 0 {
            self.encoder.force_intra_frame();
        }
        let encoded = self.encoder.encode(&yuv).context("openh264 encode")?;
        let annex_b = encoded.to_vec();

        let (sps, pps, avcc_bytes, is_sync) = annex_b_to_avcc(&annex_b);
        if self.mp4_writer.is_none() {
            let sps = sps.context("missing SPS on initial openh264 keyframe")?;
            let pps = pps.context("missing PPS on initial openh264 keyframe")?;
            let file = File::create(&self.out_path).context("create fallback mp4 file")?;
            let mp4_config = mp4::Mp4Config {
                major_brand: str::parse("isom")?,
                minor_version: 512,
                compatible_brands: vec![
                    str::parse("isom")?,
                    str::parse("iso2")?,
                    str::parse("avc1")?,
                    str::parse("mp41")?,
                ],
                timescale: 1000,
            };
            let mut writer = mp4::Mp4Writer::write_start(BufWriter::new(file), &mp4_config)
                .context("start mp4 writer")?;
            let track_config = mp4::TrackConfig::from(mp4::AvcConfig {
                width: self.width as u16,
                height: self.height as u16,
                seq_param_set: sps,
                pic_param_set: pps,
            });
            writer.add_track(&track_config).context("add mp4 video track")?;
            self.mp4_writer = Some(writer);
        }

        if let Some(writer) = &mut self.mp4_writer
            && !avcc_bytes.is_empty()
        {
            let duration_ms = (1000 / self.fps).max(1);
            let start_time = self.frame_index * (duration_ms as u64);
            let sample_len = avcc_bytes.len() as u64;
            let sample = mp4::Mp4Sample {
                start_time,
                duration: duration_ms,
                rendering_offset: 0,
                is_sync,
                bytes: mp4::Bytes::from(avcc_bytes),
            };
            writer.write_sample(1, &sample).context("write mp4 sample")?;
            self.bytes_written += sample_len;
        }
        self.frame_index += 1;
        Ok(())
    }

    fn finish(mut self) -> Result<()> {
        if let Some(mut writer) = self.mp4_writer.take() {
            writer.write_end().context("finalize mp4 writer")?;
        }
        Ok(())
    }
}

type AvccUnit = (Option<Vec<u8>>, Option<Vec<u8>>, Vec<u8>, bool);

fn annex_b_to_avcc(annex_b: &[u8]) -> AvccUnit {
    let mut sps = None;
    let mut pps = None;
    let mut avcc = Vec::with_capacity(annex_b.len());
    let mut is_sync = false;

    for nal in split_annex_b_nals(annex_b) {
        if nal.is_empty() {
            continue;
        }
        let nal_type = nal[0] & 0x1F;
        match nal_type {
            7 => {
                if sps.is_none() {
                    sps = Some(nal.to_vec());
                }
            }
            8 => {
                if pps.is_none() {
                    pps = Some(nal.to_vec());
                }
            }
            _ => {
                if nal_type == 5 {
                    is_sync = true;
                }
                let len = (nal.len() as u32).to_be_bytes();
                avcc.extend_from_slice(&len);
                avcc.extend_from_slice(nal);
            }
        }
    }

    (sps, pps, avcc, is_sync)
}

fn split_annex_b_nals(data: &[u8]) -> Vec<&[u8]> {
    let mut nals = Vec::new();
    let mut i = 0;
    let mut nal_start = None;

    while i < data.len() {
        let start_code_len = if i + 4 <= data.len() && data[i..i + 4] == [0, 0, 0, 1] {
            Some(4)
        } else if i + 3 <= data.len() && data[i..i + 3] == [0, 0, 1] {
            Some(3)
        } else {
            None
        };

        if let Some(sc_len) = start_code_len {
            if let Some(prev) = nal_start {
                nals.push(&data[prev..i]);
            }
            i += sc_len;
            nal_start = Some(i);
        } else {
            i += 1;
        }
    }

    if let Some(prev) = nal_start
        && prev < data.len()
    {
        nals.push(&data[prev..]);
    }
    nals
}

enum WriterBackend {
    Ffmpeg {
        child: Child,
        stdin: Option<ChildStdin>,
        started_at: Instant,
    },
    OpenH264(Box<OpenH264Mp4Writer>),
}

pub struct VideoTrackWriter {
    kind: VideoEncoderKind,
    tmp_video_path: PathBuf,
    width: u32,
    height: u32,
    fps: u32,
    bytes_written: u64,
    fallback_attempted: bool,
    backend: WriterBackend,
}

impl VideoTrackWriter {
    pub fn create(tmp_video_path: &Path, width: u32, height: u32, fps: u32) -> Result<Self> {
        let kind = probe_video_encoder();
        Self::create_with_kind(tmp_video_path, width, height, fps, kind)
    }

    fn create_with_kind(
        tmp_video_path: &Path,
        width: u32,
        height: u32,
        fps: u32,
        kind: VideoEncoderKind,
    ) -> Result<Self> {
        if kind == VideoEncoderKind::OpenH264Fallback {
            let writer = OpenH264Mp4Writer::new(tmp_video_path, width, height, fps)?;
            return Ok(Self {
                kind,
                tmp_video_path: tmp_video_path.to_path_buf(),
                width,
                height,
                fps,
                bytes_written: 0,
                fallback_attempted: false,
                backend: WriterBackend::OpenH264(Box::new(writer)),
            });
        }

        match spawn_ffmpeg_pipe(kind, width, height, fps, tmp_video_path) {
            Ok((child, stdin)) => Ok(Self {
                kind,
                tmp_video_path: tmp_video_path.to_path_buf(),
                width,
                height,
                fps,
                bytes_written: 0,
                fallback_attempted: false,
                backend: WriterBackend::Ffmpeg {
                    child,
                    stdin: Some(stdin),
                    started_at: Instant::now(),
                },
            }),
            Err(err) => {
                log::warn!("[CALL_REC] failed to spawn ffmpeg ({kind:?}): {err}; using openh264");
                let writer = OpenH264Mp4Writer::new(tmp_video_path, width, height, fps)?;
                Ok(Self {
                    kind: VideoEncoderKind::OpenH264Fallback,
                    tmp_video_path: tmp_video_path.to_path_buf(),
                    width,
                    height,
                    fps,
                    bytes_written: 0,
                    fallback_attempted: true,
                    backend: WriterBackend::OpenH264(Box::new(writer)),
                })
            }
        }
    }

    pub fn encoder_kind(&self) -> VideoEncoderKind {
        self.kind
    }

    pub fn bytes_written(&self) -> u64 {
        match &self.backend {
            WriterBackend::Ffmpeg { .. } => self.bytes_written,
            WriterBackend::OpenH264(w) => w.bytes_written,
        }
    }

    pub fn write_bgra_frame(&mut self, bgra: &[u8]) -> Result<()> {
        let write_res = match &mut self.backend {
            WriterBackend::Ffmpeg { stdin, .. } => {
                if let Some(pipe) = stdin.as_mut() {
                    pipe.write_all(bgra)
                } else {
                    Err(std::io::Error::new(
                        std::io::ErrorKind::BrokenPipe,
                        "ffmpeg stdin already closed",
                    ))
                }
            }
            WriterBackend::OpenH264(writer) => {
                return writer.write_bgra_frame(bgra);
            }
        };

        match write_res {
            Ok(()) => {
                self.bytes_written += bgra.len() as u64;
                Ok(())
            }
            Err(err) => {
                let can_fallback = !self.fallback_attempted
                    && self.kind.is_gpu()
                    && matches!(
                        &self.backend,
                        WriterBackend::Ffmpeg { started_at, .. }
                            if started_at.elapsed() < FALLBACK_WINDOW
                    );

                if !can_fallback {
                    return Err(err.into());
                }

                self.fallback_attempted = true;
                log::warn!(
                    "[CALL_REC] GPU ffmpeg pipe ({:?}) failed early ({err}); falling back",
                    self.kind
                );

                if let WriterBackend::Ffmpeg {
                    mut child,
                    mut stdin,
                    ..
                } = std::mem::replace(
                    &mut self.backend,
                    WriterBackend::OpenH264(Box::new(OpenH264Mp4Writer::new(
                        &self.tmp_video_path,
                        self.width,
                        self.height,
                        self.fps,
                    )?)),
                ) {
                    drop(stdin.take());
                    let _ = child.kill();
                    let _ = child.wait();
                }

                if let Ok((child, stdin)) = spawn_ffmpeg_pipe(
                    VideoEncoderKind::Libx264,
                    self.width,
                    self.height,
                    self.fps,
                    &self.tmp_video_path,
                ) {
                    self.kind = VideoEncoderKind::Libx264;
                    self.backend = WriterBackend::Ffmpeg {
                        child,
                        stdin: Some(stdin),
                        started_at: Instant::now(),
                    };
                } else {
                    self.kind = VideoEncoderKind::OpenH264Fallback;
                }

                self.write_bgra_frame(bgra)
            }
        }
    }

    pub fn finish_and_mux(self, audio_ogg_path: &Path, final_mp4_path: &Path) -> Result<u64> {
        let tmp_video_path = self.tmp_video_path;
        let used_ffmpeg = !matches!(self.kind, VideoEncoderKind::OpenH264Fallback);

        match self.backend {
            WriterBackend::Ffmpeg {
                mut child,
                mut stdin,
                ..
            } => {
                drop(stdin.take());
                let status = child.wait().context("wait for ffmpeg video pipe")?;
                if !status.success() {
                    log::warn!("[CALL_REC] ffmpeg video pipe exited with {status}");
                }
            }
            WriterBackend::OpenH264(writer) => {
                writer.finish()?;
            }
        }

        let muxed = if used_ffmpeg && audio_ogg_path.exists() {
            mux_ffmpeg(&tmp_video_path, audio_ogg_path, final_mp4_path)
        } else {
            false
        };

        if !muxed
            && tmp_video_path != final_mp4_path
            && std::fs::rename(&tmp_video_path, final_mp4_path).is_err()
        {
            std::fs::copy(&tmp_video_path, final_mp4_path)
                .context("copy video track to final mp4")?;
        }

        if tmp_video_path != final_mp4_path {
            let _ = std::fs::remove_file(&tmp_video_path);
        }

        let size = std::fs::metadata(final_mp4_path)
            .context("stat final mp4")?
            .len();
        Ok(size)
    }
}

fn spawn_ffmpeg_pipe(
    kind: VideoEncoderKind,
    width: u32,
    height: u32,
    fps: u32,
    out_tmp_mp4: &Path,
) -> Result<(Child, ChildStdin)> {
    let args = build_ffmpeg_pipe_args(kind, width, height, fps, out_tmp_mp4);
    let mut child = new_ffmpeg_command()
        .args(&args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .context("spawn ffmpeg")?;
    let stdin = child.stdin.take().context("take ffmpeg stdin")?;
    Ok((child, stdin))
}

fn mux_ffmpeg(tmp_video_path: &Path, audio_ogg_path: &Path, final_mp4_path: &Path) -> bool {
    let run = |audio_codec: &[&str]| -> bool {
        let mut cmd = new_ffmpeg_command();
        cmd.args([
            "-hide_banner",
            "-loglevel",
            "warning",
            "-y",
            "-i",
        ])
        .arg(tmp_video_path)
        .arg("-i")
        .arg(audio_ogg_path)
        .args(["-c:v", "copy"])
        .args(audio_codec)
        .args(["-shortest", "-movflags", "+faststart"])
        .arg(final_mp4_path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
        cmd.status().is_ok_and(|s| s.success())
    };

    if run(&["-c:a", "aac", "-b:a", "128k"]) {
        return true;
    }
    log::warn!("[CALL_REC] AAC remux failed; retrying with audio stream copy");
    if run(&["-c:a", "copy"]) {
        return true;
    }
    log::warn!("[CALL_REC] audio mux failed; keeping video-only mp4");
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn amf_bgra_pipe_args_have_no_yuv420p_or_mf() {
        let args = build_ffmpeg_pipe_args(
            VideoEncoderKind::AmfBgra,
            1280,
            720,
            15,
            Path::new("tmp_video.mp4"),
        );
        let joined = args.join(" ");
        assert!(joined.contains("-c:v h264_amf"));
        assert!(joined.contains("-usage webcam -quality speed -rc cqp -vbaq 0"));
        assert!(!joined.contains("yuv420p"));
        assert!(!joined.contains("h264_mf"));
        assert!(!joined.contains("-vf"));
    }

    #[test]
    fn other_encoder_pipe_args_match_expected_flags() {
        let vt = build_ffmpeg_pipe_args(
            VideoEncoderKind::VideoToolbox,
            1280,
            720,
            15,
            Path::new("out.mp4"),
        )
        .join(" ");
        assert!(vt.contains("-vf format=nv12 -c:v h264_videotoolbox -q:v 65 -g 30"));

        let nv = build_ffmpeg_pipe_args(
            VideoEncoderKind::Nvenc,
            1280,
            720,
            15,
            Path::new("out.mp4"),
        )
        .join(" ");
        assert!(nv.contains("-vf format=nv12 -c:v h264_nvenc -preset p4 -tune ll -rc vbr -cq 26 -b:v 0 -g 30"));

        let x264 = build_ffmpeg_pipe_args(
            VideoEncoderKind::Libx264,
            1280,
            720,
            15,
            Path::new("out.mp4"),
        )
        .join(" ");
        assert!(x264.contains("-vf format=yuv420p -c:v libx264 -preset veryfast -tune zerolatency -crf 26 -g 30"));
    }

    #[test]
    fn openh264_fallback_writes_valid_mp4() {
        let dir = tempfile::tempdir().expect("tempdir");
        let tmp_mp4 = dir.path().join("tmp.mp4");
        let final_mp4 = dir.path().join("final.mp4");
        let missing_ogg = dir.path().join("missing.ogg");

        let w = 128u32;
        let h = 96u32;
        let mut writer = VideoTrackWriter::create_with_kind(
            &tmp_mp4,
            w,
            h,
            RECORD_FPS,
            VideoEncoderKind::OpenH264Fallback,
        )
        .expect("create openh264 writer");
        assert_eq!(writer.encoder_kind(), VideoEncoderKind::OpenH264Fallback);

        let bgra = vec![0x40u8; (w * h * 4) as usize];
        for _ in 0..3 {
            writer.write_bgra_frame(&bgra).expect("write bgra frame");
        }
        assert!(writer.bytes_written() > 0);

        let size = writer
            .finish_and_mux(&missing_ogg, &final_mp4)
            .expect("finish_and_mux");
        assert!(size > 0);
        assert!(final_mp4.exists());

        let file = File::open(&final_mp4).expect("open final mp4");
        let reader = mp4::Mp4Reader::read_header(std::io::BufReader::new(file), size)
            .expect("read valid mp4 header");
        assert_eq!(reader.tracks().len(), 1);
    }
}
