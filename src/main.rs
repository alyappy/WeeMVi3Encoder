mod encoder;

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, anyhow, bail};
use clap::{Parser, ValueEnum};

use crate::encoder::{AudioCodec, EncodeConfig, PixelFormatPref, encode_wmv3, list_wma_output_types};

#[derive(Debug, Clone, Copy, ValueEnum)]
enum AudioCodecArg {
    /// Windows Media Audio 9 Professional (0x0162) — default for Kirikiri Z / krmovie.dll
    Wmapro,
    /// Windows Media Audio 8/9 Standard (0x0161)
    Wmav2,
    /// Strip audio (video-only WMV3)
    None,
}

impl From<AudioCodecArg> for AudioCodec {
    fn from(v: AudioCodecArg) -> Self {
        match v {
            AudioCodecArg::Wmapro => AudioCodec::WmaPro,
            AudioCodecArg::Wmav2 => AudioCodec::WmaV2,
            AudioCodecArg::None => AudioCodec::None,
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum PixFmtArg {
    /// Packed YUV 4:2:2 (recommended: avoids 1080/1088 planar chroma shift)
    Yuy2,
    /// Packed 32-bit RGB
    Rgb32,
    /// Planar NV12
    Nv12,
}

impl From<PixFmtArg> for PixelFormatPref {
    fn from(v: PixFmtArg) -> Self {
        match v {
            PixFmtArg::Yuy2 => PixelFormatPref::Yuy2,
            PixFmtArg::Rgb32 => PixelFormatPref::Rgb32,
            PixFmtArg::Nv12 => PixelFormatPref::Nv12,
        }
    }
}

#[derive(Parser, Debug)]
#[command(
    name = "WeeMVi3Encoder",
    version,
    about = "Native Windows Media Foundation WMV3 (Windows Media Video 9) + WMAPro/WMAv2 encoder",
    long_about = "Encodes video files into genuine Microsoft WMV3 (Main Profile) + WMAPro/WMAv2 ASF (.wmv) using Windows Media Foundation.\nBuilt for Visual Novel engines like Kirikiri Z (krmovie.dll) where FFmpeg's WMV2/Lavf output fails or drops video."
)]
struct Cli {
    /// Input video file (MP4, WMV, AVI, MOV, MKV, etc.)
    input: Option<PathBuf>,

    /// Output .wmv path (optional; defaults to <input>_wmv3.wmv)
    output_pos: Option<PathBuf>,

    /// Explicit output .wmv path (overrides positional output)
    #[arg(short, long)]
    output: Option<PathBuf>,

    /// Target video bitrate (e.g. 7500k, 8M, 8000000)
    #[arg(short = 'b', long = "video-bitrate", default_value = "7500k")]
    video_bitrate: String,

    /// Audio codec to encode with Windows Media Audio encoder
    #[arg(short = 'a', long = "audio-codec", value_enum, default_value_t = AudioCodecArg::Wmapro)]
    audio_codec: AudioCodecArg,

    /// Target audio bitrate (e.g. 256k, 192k; default: 256k for wmapro, 192k for wmav2)
    #[arg(long = "audio-bitrate")]
    audio_bitrate: Option<String>,

    /// Audio sample rate in Hz
    #[arg(long = "sample-rate", default_value_t = 44100)]
    sample_rate: u32,

    /// Audio channel count (1 = mono, 2 = stereo)
    #[arg(long = "channels", default_value_t = 2)]
    channels: u32,

    /// Override output framerate (e.g. 30000/1001, 30, 29.97, 60)
    #[arg(long = "fps")]
    fps: Option<String>,

    /// Resize video via FFmpeg pre-pass (e.g. 1920x1080, 1280x720)
    #[arg(long = "size")]
    size: Option<String>,

    /// Burn ASS/SRT subtitles via FFmpeg pre-pass before WMV3 encoding
    #[arg(long = "sub")]
    subtitle: Option<PathBuf>,

    /// Custom fonts directory used when burning ASS subtitles with --sub
    #[arg(long = "fonts-dir")]
    fonts_dir: Option<PathBuf>,

    /// Intermediate decoded pixel format fed to WMV3 encoder
    #[arg(long = "pix-fmt", value_enum, default_value_t = PixFmtArg::Yuy2)]
    pix_fmt: PixFmtArg,

    /// Force FFmpeg pre-normalization to clean MP4 before WMV3 encoding
    #[arg(long = "use-ffmpeg")]
    use_ffmpeg: bool,

    /// Keep temporary intermediate MP4 when FFmpeg pre-pass is used
    #[arg(long = "keep-temp")]
    keep_temp: bool,

    /// Suppress progress output
    #[arg(short, long)]
    quiet: bool,

    /// List available Windows Media Audio output profiles installed on this system and exit
    #[arg(long = "list-audio-types")]
    list_audio_types: bool,
}

fn parse_bitrate(s: &str) -> Result<u32> {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        bail!("Bitrate cannot be empty");
    }
    let last = trimmed.chars().last().unwrap();
    let (num_str, mult): (&str, f64) = match last {
        'k' | 'K' => (&trimmed[..trimmed.len() - 1], 1_000.0),
        'm' | 'M' => (&trimmed[..trimmed.len() - 1], 1_000_000.0),
        _ => (trimmed, 1.0),
    };
    let val: f64 = num_str
        .trim()
        .parse()
        .with_context(|| format!("Invalid bitrate '{s}' (examples: 7500k, 8M, 8000000)"))?;
    if !val.is_finite() || val <= 0.0 {
        bail!("Bitrate must be positive: '{s}'");
    }
    Ok((val * mult).round() as u32)
}

fn parse_fps(s: &str) -> Result<(u32, u32)> {
    let t = s.trim();
    if let Some((a, b)) = t.split_once('/') {
        let num: u32 = a.trim().parse().with_context(|| format!("Invalid fps numerator '{a}'"))?;
        let den: u32 = b.trim().parse().with_context(|| format!("Invalid fps denominator '{b}'"))?;
        if num == 0 || den == 0 {
            bail!("FPS numerator and denominator must be non-zero");
        }
        return Ok((num, den));
    }
    let f: f64 = t
        .parse()
        .with_context(|| format!("Invalid fps '{s}' (examples: 30000/1001, 29.97, 30, 60)"))?;
    if !f.is_finite() || f <= 0.0 {
        bail!("FPS must be positive: '{s}'");
    }
    if (f - 29.97).abs() < 0.01 {
        Ok((30000, 1001))
    } else if (f - 23.976).abs() < 0.01 {
        Ok((24000, 1001))
    } else if (f - 59.94).abs() < 0.01 {
        Ok((60000, 1001))
    } else if (f - f.round()).abs() < 1e-6 {
        Ok((f.round() as u32, 1))
    } else {
        Ok(((f * 1000.0).round() as u32, 1000))
    }
}

fn parse_size(s: &str) -> Result<(u32, u32)> {
    let t = s.trim().to_ascii_lowercase();
    let (w, h) = t
        .split_once('x')
        .or_else(|| t.split_once(':'))
        .ok_or_else(|| anyhow!("Invalid size '{s}' (expected WxH, e.g. 1920x1080)"))?;
    let width: u32 = w.parse().with_context(|| format!("Invalid width '{w}'"))?;
    let height: u32 = h.parse().with_context(|| format!("Invalid height '{h}'"))?;
    if width == 0 || height == 0 || width % 2 != 0 || height % 2 != 0 {
        bail!("Width and height must be positive even numbers: {width}x{height}");
    }
    Ok((width, height))
}

fn escape_ffmpeg_filter_path(p: &Path) -> String {
    let abs = std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let s = abs.to_string_lossy();
    // Strip Windows extended-length prefix \\?\
    let clean = s.strip_prefix(r"\\?\").unwrap_or(&s);
    clean
        .replace('\\', "/")
        .replace(':', r"\:")
        .replace('\'', r"\'")
}

fn needs_ffmpeg_container(path: &Path) -> bool {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    matches!(ext.as_str(), "mkv" | "webm" | "ogv" | "flv" | "ts" | "m2ts" | "vob" | "gif")
}

struct TempFileGuard {
    path: PathBuf,
    keep: bool,
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if !self.keep {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

fn run_ffmpeg_prepass(
    input: &Path,
    subtitle: Option<&Path>,
    fonts_dir: Option<&Path>,
    size: Option<(u32, u32)>,
    fps_override: Option<(u32, u32)>,
    sample_rate: u32,
    channels: u32,
    strip_audio: bool,
    keep_temp: bool,
    quiet: bool,
) -> Result<TempFileGuard> {
    let pid = std::process::id();
    let stem = input
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("input");
    let tmp_path = std::env::temp_dir().join(format!("weemvi3_{stem}_{pid}.mp4"));

    let mut vf_parts: Vec<String> = Vec::new();
    if let Some((w, h)) = size {
        vf_parts.push(format!("scale={w}:{h}:flags=lanczos"));
    }
    if let Some(sub) = subtitle {
        if !sub.exists() {
            bail!("Subtitle file not found: {}", sub.display());
        }
        let sub_esc = escape_ffmpeg_filter_path(sub);
        let ext = sub
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        let filter_name = if ext == "ass" || ext == "ssa" {
            "ass"
        } else {
            "subtitles"
        };
        if let Some(fdir) = fonts_dir {
            let f_esc = escape_ffmpeg_filter_path(fdir);
            vf_parts.push(format!("{filter_name}='{sub_esc}':fontsdir='{f_esc}'"));
        } else {
            vf_parts.push(format!("{filter_name}='{sub_esc}'"));
        }
    }

    let mut cmd = Command::new("ffmpeg");
    cmd.arg("-y")
        .arg("-hide_banner")
        .arg("-loglevel")
        .arg(if quiet { "error" } else { "warning" })
        .arg("-i")
        .arg(input);

    if !vf_parts.is_empty() {
        cmd.arg("-vf").arg(vf_parts.join(","));
    }
    if let Some((n, d)) = fps_override {
        cmd.arg("-r").arg(format!("{n}/{d}"));
    }

    cmd.args([
        "-c:v", "libx264", "-preset", "fast", "-crf", "14", "-pix_fmt", "yuv420p",
    ]);

    if strip_audio {
        cmd.arg("-an");
    } else {
        cmd.args(["-c:a", "aac", "-b:a", "320k"])
            .arg("-ar")
            .arg(sample_rate.to_string())
            .arg("-ac")
            .arg(channels.to_string());
    }

    cmd.args(["-movflags", "+faststart"]).arg(&tmp_path);

    if !quiet {
        println!("  Pre-pass: running FFmpeg -> {}", tmp_path.display());
    }

    let status = cmd
        .stdin(Stdio::null())
        .status()
        .context("Failed to execute 'ffmpeg' (make sure ffmpeg is installed and on PATH)")?;

    if !status.success() {
        let _ = std::fs::remove_file(&tmp_path);
        bail!("FFmpeg pre-pass exited with status {status}");
    }

    Ok(TempFileGuard {
        path: tmp_path,
        keep: keep_temp,
    })
}

fn default_output_path(input: &Path) -> PathBuf {
    let stem = input
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("output");
    let parent = input.parent().unwrap_or_else(|| Path::new("."));
    parent.join(format!("{stem}_wmv3.wmv"))
}

fn format_bytes(bytes: u64) -> String {
    const MIB: f64 = 1024.0 * 1024.0;
    if bytes as f64 >= MIB {
        format!("{:.2} MiB ({bytes} B)", bytes as f64 / MIB)
    } else {
        format!("{:.1} KiB ({bytes} B)", bytes as f64 / 1024.0)
    }
}

fn main() -> Result<()> {
    let cli = Cli::parse();

    if cli.list_audio_types {
        for (label, codec) in [
            ("WMAPro (MFAudioFormat_WMAudioV9 / 0x0162)", AudioCodec::WmaPro),
            ("WMAv2  (MFAudioFormat_WMAudioV8 / 0x0161)", AudioCodec::WmaV2),
        ] {
            println!("=== {label} ===");
            let types = list_wma_output_types(codec)?;
            for (sr, ch, bits, bps) in types {
                println!(
                    "  {:6} Hz | {} ch | {:2}-bit | {:7} bps ({:.1} kbps)",
                    sr,
                    ch,
                    bits,
                    bps,
                    bps as f64 / 1000.0
                );
            }
        }
        return Ok(());
    }

    let input = cli
        .input
        .ok_or_else(|| anyhow!("Missing <INPUT> video file. Run with --help for usage."))?;
    if !input.exists() {
        bail!("Input file does not exist: {}", input.display());
    }

    let output = cli
        .output
        .or(cli.output_pos)
        .unwrap_or_else(|| default_output_path(&input));

    if std::fs::canonicalize(&input).ok() == std::fs::canonicalize(&output).ok() && output.exists()
    {
        bail!("Input and output paths cannot be the same file");
    }

    let audio_codec: AudioCodec = cli.audio_codec.into();
    let video_bitrate = parse_bitrate(&cli.video_bitrate)?;
    let default_ab = match audio_codec {
        AudioCodec::WmaPro => "256k",
        AudioCodec::WmaV2 => "192k",
        AudioCodec::None => "0",
    };
    let audio_bitrate = match (&cli.audio_bitrate, audio_codec) {
        (_, AudioCodec::None) => 0,
        (Some(s), _) => parse_bitrate(s)?,
        (None, _) => parse_bitrate(default_ab)?,
    };
    let fps_override = match cli.fps.as_deref() {
        Some(s) => Some(parse_fps(s)?),
        None => None,
    };
    let size_override = match cli.size.as_deref() {
        Some(s) => Some(parse_size(s)?),
        None => None,
    };

    if !cli.quiet {
        println!("WeeMVi3Encoder v{}", env!("CARGO_PKG_VERSION"));
        println!("  Input  : {}", input.display());
        println!("  Target : {}", output.display());
    }

    let need_prepass = cli.use_ffmpeg
        || cli.subtitle.is_some()
        || size_override.is_some()
        || needs_ffmpeg_container(&input);

    let cfg = EncodeConfig {
        video_bitrate,
        audio_codec,
        audio_bitrate,
        sample_rate: cli.sample_rate,
        channels: cli.channels,
        pixel_format: cli.pix_fmt.into(),
        fps_override,
        quiet: cli.quiet,
    };

    let _temp_guard: Option<TempFileGuard>;
    let report = if need_prepass {
        let g = run_ffmpeg_prepass(
            &input,
            cli.subtitle.as_deref(),
            cli.fonts_dir.as_deref(),
            size_override,
            fps_override,
            cli.sample_rate,
            cli.channels,
            audio_codec == AudioCodec::None,
            cli.keep_temp,
            cli.quiet,
        )?;
        let res = encode_wmv3(&g.path, &output, &cfg)?;
        _temp_guard = Some(g);
        res
    } else {
        match encode_wmv3(&input, &output, &cfg) {
            Ok(r) => {
                _temp_guard = None;
                r
            }
            Err(first_err) => {
                if !cli.quiet {
                    eprintln!("  Direct Media Foundation read failed ({first_err:#}); retrying via FFmpeg pre-pass...");
                }
                let g = run_ffmpeg_prepass(
                    &input,
                    None,
                    None,
                    None,
                    fps_override,
                    cli.sample_rate,
                    cli.channels,
                    audio_codec == AudioCodec::None,
                    cli.keep_temp,
                    cli.quiet,
                )
                .with_context(|| {
                    format!("Direct encode failed ({first_err:#}) and FFmpeg fallback also failed")
                })?;
                let res = encode_wmv3(&g.path, &output, &cfg)?;
                _temp_guard = Some(g);
                res
            }
        }
    };

    if !cli.quiet {
        let avg_fps = if report.elapsed_secs > 0.0 {
            report.video_frames as f64 / report.elapsed_secs
        } else {
            0.0
        };
        let src_fps = if report.fps_den > 0 {
            report.fps_num as f64 / report.fps_den as f64
        } else {
            0.0
        };
        let audio_note = if report.has_audio {
            format!(
                ", {} audio samples @ {} kbps",
                report.audio_samples,
                report.audio_bitrate_actual / 1000
            )
        } else {
            ", no audio".to_string()
        };
        println!(
            "Done! {}x{} @ {:.2} fps | {} frames{} in {:.2}s ({:.1} fps) -> {}",
            report.width,
            report.height,
            src_fps,
            report.video_frames,
            audio_note,
            report.elapsed_secs,
            avg_fps,
            format_bytes(report.output_bytes)
        );
    }

    Ok(())
}
