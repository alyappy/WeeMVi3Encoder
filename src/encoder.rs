use std::io::{self, Write};
use std::path::Path;
use std::time::Instant;

use anyhow::{Context, Result, anyhow, bail};
use windows::Win32::Media::MediaFoundation::{
    IMFAttributes, IMFCollection, IMFMediaType, IMFSample, IMFSinkWriter, IMFSourceReader,
    MF_MT_AUDIO_AVG_BYTES_PER_SECOND,
    MF_MT_AUDIO_BITS_PER_SAMPLE, MF_MT_AUDIO_NUM_CHANNELS, MF_MT_AUDIO_SAMPLES_PER_SECOND,
    MF_MT_AVG_BITRATE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE,
    MF_MT_PIXEL_ASPECT_RATIO, MF_MT_SUBTYPE, MF_PD_DURATION, MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS,
    MF_SOURCE_READER_ANY_STREAM, MF_SOURCE_READER_FIRST_AUDIO_STREAM,
    MF_SOURCE_READER_FIRST_VIDEO_STREAM, MF_SOURCE_READER_MEDIASOURCE,
    MF_SOURCE_READERF_ENDOFSTREAM, MF_TRANSCODE_CONTAINERTYPE, MF_VERSION, MFAudioFormat_PCM,
    MFAudioFormat_WMAudioV8, MFAudioFormat_WMAudioV9, MFCreateAttributes, MFCreateMediaType,
    MFCreateSinkWriterFromURL, MFCreateSourceReaderFromURL, MFMediaType_Audio, MFMediaType_Video,
    MFShutdown, MFStartup, MFSTARTUP_FULL, MFT_ENUM_FLAG_ALL, MFTranscodeContainerType_ASF,
    MFTranscodeGetAudioOutputAvailableTypes, MFVideoFormat_NV12, MFVideoFormat_RGB32,
    MFVideoFormat_WMV3, MFVideoFormat_YUY2, MFVideoInterlace_Progressive,
};
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize};
use windows::Win32::System::Com::StructuredStorage::PropVariantToUInt64;
use windows::core::{GUID, HSTRING, Interface};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioCodec {
    WmaPro,
    WmaV2,
    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PixelFormatPref {
    Yuy2,
    Rgb32,
    Nv12,
}

#[derive(Debug, Clone)]
pub struct EncodeConfig {
    pub video_bitrate: u32,
    pub audio_codec: AudioCodec,
    pub audio_bitrate: u32,
    pub sample_rate: u32,
    pub channels: u32,
    pub pixel_format: PixelFormatPref,
    pub fps_override: Option<(u32, u32)>,
    pub quiet: bool,
}

#[derive(Debug, Clone)]
pub struct EncodeReport {
    pub width: u32,
    pub height: u32,
    pub fps_num: u32,
    pub fps_den: u32,
    pub video_frames: u64,
    pub audio_samples: u64,
    pub has_audio: bool,
    pub audio_bitrate_actual: u32,
    pub elapsed_secs: f64,
    pub output_bytes: u64,
}

struct MfGuard {
    com_init: bool,
    mf_init: bool,
}

impl MfGuard {
    fn new() -> Result<Self> {
        unsafe {
            let hr = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            let com_init = hr.is_ok();
            // RPC_E_CHANGED_MODE (0x80010106) is harmless if COM is already initialized on another mode.
            if !com_init && hr.0 != -2147417850_i32 {
                hr.ok().context("CoInitializeEx failed")?;
            }
            MFStartup(MF_VERSION, MFSTARTUP_FULL).context("MFStartup failed")?;
            Ok(Self {
                com_init,
                mf_init: true,
            })
        }
    }
}

impl Drop for MfGuard {
    fn drop(&mut self) {
        unsafe {
            if self.mf_init {
                let _ = MFShutdown();
            }
            if self.com_init {
                CoUninitialize();
            }
        }
    }
}

#[inline]
fn pack_u64(hi: u32, lo: u32) -> u64 {
    ((hi as u64) << 32) | (lo as u64)
}

#[inline]
fn unpack_u64(v: u64) -> (u32, u32) {
    ((v >> 32) as u32, (v & 0xFFFF_FFFF) as u32)
}

fn pix_guid(pref: PixelFormatPref) -> GUID {
    match pref {
        PixelFormatPref::Yuy2 => MFVideoFormat_YUY2,
        PixelFormatPref::Rgb32 => MFVideoFormat_RGB32,
        PixelFormatPref::Nv12 => MFVideoFormat_NV12,
    }
}

fn pix_name(g: GUID) -> &'static str {
    if g == MFVideoFormat_YUY2 {
        "YUY2 (packed 4:2:2)"
    } else if g == MFVideoFormat_RGB32 {
        "RGB32 (packed 32-bit)"
    } else if g == MFVideoFormat_NV12 {
        "NV12 (planar 4:2:0)"
    } else {
        "other"
    }
}

fn candidate_pixel_formats(pref: PixelFormatPref) -> [GUID; 3] {
    // Always prefer packed formats over planar to avoid 1080 vs 1088 H.264 chroma-plane stride offsets.
    match pref {
        PixelFormatPref::Yuy2 => [MFVideoFormat_YUY2, MFVideoFormat_RGB32, MFVideoFormat_NV12],
        PixelFormatPref::Rgb32 => [MFVideoFormat_RGB32, MFVideoFormat_YUY2, MFVideoFormat_NV12],
        PixelFormatPref::Nv12 => [MFVideoFormat_NV12, MFVideoFormat_YUY2, MFVideoFormat_RGB32],
    }
}

pub fn list_wma_output_types(codec: AudioCodec) -> Result<Vec<(u32, u32, u32, u32)>> {
    let _guard = MfGuard::new()?;
    let subtype = match codec {
        AudioCodec::WmaPro => MFAudioFormat_WMAudioV9,
        AudioCodec::WmaV2 => MFAudioFormat_WMAudioV8,
        AudioCodec::None => return Ok(Vec::new()),
    };
    unsafe {
        let col: IMFCollection =
            MFTranscodeGetAudioOutputAvailableTypes(&subtype, MFT_ENUM_FLAG_ALL.0 as u32, None)
                .context("MFTranscodeGetAudioOutputAvailableTypes failed")?;
        let count = col.GetElementCount()?;
        let mut results = Vec::with_capacity(count as usize);
        for i in 0..count {
            if let Ok(unk) = col.GetElement(i) {
                if let Ok(mt) = unk.cast::<IMFMediaType>() {
                    let sr = mt.GetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND).unwrap_or(0);
                    let ch = mt.GetUINT32(&MF_MT_AUDIO_NUM_CHANNELS).unwrap_or(0);
                    let bits = mt.GetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE).unwrap_or(0);
                    let bps = mt
                        .GetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND)
                        .unwrap_or(0)
                        .saturating_mul(8);
                    results.push((sr, ch, bits, bps));
                }
            }
        }
        Ok(results)
    }
}

unsafe fn pick_audio_output_type(
    codec: AudioCodec,
    target_sr: u32,
    target_ch: u32,
    target_bps: u32,
) -> Result<(IMFMediaType, u32)> {
    let subtype = match codec {
        AudioCodec::WmaPro => MFAudioFormat_WMAudioV9,
        AudioCodec::WmaV2 => MFAudioFormat_WMAudioV8,
        AudioCodec::None => bail!("AudioCodec::None has no output type"),
    };
    let col: IMFCollection = unsafe {
        MFTranscodeGetAudioOutputAvailableTypes(&subtype, MFT_ENUM_FLAG_ALL.0 as u32, None)
    }
    .context("Failed to enumerate Windows Media Audio encoder output types")?;
    let count = unsafe { col.GetElementCount()? };

    let mut best: Option<(IMFMediaType, u32, u64)> = None;
    for i in 0..count {
        let Ok(unk) = (unsafe { col.GetElement(i) }) else {
            continue;
        };
        let Ok(mt) = unk.cast::<IMFMediaType>() else {
            continue;
        };
        let sr = unsafe { mt.GetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND).unwrap_or(0) };
        let ch = unsafe { mt.GetUINT32(&MF_MT_AUDIO_NUM_CHANNELS).unwrap_or(0) };
        let bits = unsafe { mt.GetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE).unwrap_or(0) };
        let abps = unsafe { mt.GetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND).unwrap_or(0) };
        let bps = abps.saturating_mul(8);

        if sr == target_sr && ch == target_ch && (bits == 0 || bits == 16) {
            let diff = (bps as i64 - target_bps as i64).unsigned_abs();
            if best.as_ref().is_none_or(|b| diff < b.2) {
                best = Some((mt, bps, diff));
            }
        }
    }

    if let Some((mt, bps, _)) = best {
        return Ok((mt, bps));
    }

    // Fallback: relax sample rate check if target_sr wasn't available for this codec/channel combo
    for i in 0..count {
        let Ok(unk) = (unsafe { col.GetElement(i) }) else {
            continue;
        };
        let Ok(mt) = unk.cast::<IMFMediaType>() else {
            continue;
        };
        let ch = unsafe { mt.GetUINT32(&MF_MT_AUDIO_NUM_CHANNELS).unwrap_or(0) };
        let bits = unsafe { mt.GetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE).unwrap_or(0) };
        let bps = unsafe {
            mt.GetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND)
                .unwrap_or(0)
                .saturating_mul(8)
        };
        if ch == target_ch && (bits == 0 || bits == 16) {
            let diff = (bps as i64 - target_bps as i64).unsigned_abs();
            if best.as_ref().is_none_or(|b| diff < b.2) {
                best = Some((mt, bps, diff));
            }
        }
    }

    best.map(|(mt, bps, _)| (mt, bps)).ok_or_else(|| {
        anyhow!(
            "No compatible Windows Media Audio output type found (codec={codec:?}, sr={target_sr}, ch={target_ch})"
        )
    })
}

unsafe fn query_duration_100ns(reader: &IMFSourceReader) -> Option<u64> {
    let pv = unsafe {
        reader
            .GetPresentationAttribute(MF_SOURCE_READER_MEDIASOURCE.0 as u32, &MF_PD_DURATION)
            .ok()?
    };
    unsafe { PropVariantToUInt64(&pv).ok() }
}

unsafe fn find_source_stream_indices(reader: &IMFSourceReader) -> (Option<u32>, Option<u32>) {
    let mut src_audio = None;
    let mut src_video = None;
    for idx in 0..16u32 {
        let Ok(mt) = (unsafe { reader.GetCurrentMediaType(idx) }) else {
            break;
        };
        let Ok(major) = (unsafe { mt.GetMajorType() }) else {
            continue;
        };
        if major == MFMediaType_Audio && src_audio.is_none() {
            src_audio = Some(idx);
        } else if major == MFMediaType_Video && src_video.is_none() {
            src_video = Some(idx);
        }
    }
    (src_audio, src_video)
}

pub fn encode_wmv3(input: &Path, output: &Path, cfg: &EncodeConfig) -> Result<EncodeReport> {
    let _guard = MfGuard::new()?;

    if let Some(parent) = output.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("Failed to create output directory {}", parent.display()))?;
        }
    }

    let in_url = HSTRING::from(input.as_os_str());
    let out_url = HSTRING::from(output.as_os_str());

    unsafe {
        // 1. Open input with Media Foundation SourceReader
        let reader: IMFSourceReader = MFCreateSourceReaderFromURL(&in_url, None).with_context(|| {
            format!(
                "Media Foundation could not open '{}' directly (unsupported container/codec)",
                input.display()
            )
        })?;

        let total_dur_100ns = query_duration_100ns(&reader);

        // Read native video stream info
        let nat_v = reader
            .GetNativeMediaType(MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32, 0)
            .context("Input file has no readable video stream")?;
        let frame_size = nat_v
            .GetUINT64(&MF_MT_FRAME_SIZE)
            .context("Failed to read input video frame size")?;
        let (width, height) = unpack_u64(frame_size);
        let frame_rate = if let Some((n, d)) = cfg.fps_override {
            pack_u64(n, d)
        } else {
            nat_v
                .GetUINT64(&MF_MT_FRAME_RATE)
                .unwrap_or_else(|_| pack_u64(30000, 1001))
        };
        let (fps_num, fps_den) = unpack_u64(frame_rate);

        // Detect whether audio exists and is wanted
        let has_src_audio = cfg.audio_codec != AudioCodec::None
            && reader
                .GetNativeMediaType(MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32, 0)
                .is_ok();

        let (actual_dec_a, out_a_opt, actual_audio_bps) = if has_src_audio {
            let (out_a, abps) = pick_audio_output_type(
                cfg.audio_codec,
                cfg.sample_rate,
                cfg.channels,
                cfg.audio_bitrate,
            )?;
            let out_sr = out_a
                .GetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND)
                .unwrap_or(cfg.sample_rate);
            let out_ch = out_a
                .GetUINT32(&MF_MT_AUDIO_NUM_CHANNELS)
                .unwrap_or(cfg.channels);

            let dec_a = MFCreateMediaType()?;
            dec_a.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
            dec_a.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM)?;
            dec_a.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, out_sr)?;
            dec_a.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, out_ch)?;
            dec_a.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
            reader
                .SetCurrentMediaType(MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32, None, &dec_a)
                .context("Failed to configure PCM audio decoder on SourceReader")?;
            let cur_a =
                reader.GetCurrentMediaType(MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32)?;
            (Some(cur_a), Some(out_a), abps)
        } else {
            // Explicitly deselect audio stream if user requested --audio-codec none
            let _ = reader.SetStreamSelection(MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32, false);
            (None, None, 0)
        };

        // Configure decoded video pixel format on SourceReader (packed YUY2 first!)
        let cands = candidate_pixel_formats(cfg.pixel_format);
        let mut chosen_pix = pix_guid(cfg.pixel_format);
        let mut actual_dec_v: Option<IMFMediaType> = None;
        for pix in cands {
            let dec_v = MFCreateMediaType()?;
            dec_v.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            dec_v.SetGUID(&MF_MT_SUBTYPE, &pix)?;
            if reader
                .SetCurrentMediaType(MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32, None, &dec_v)
                .is_ok()
            {
                actual_dec_v = Some(
                    reader.GetCurrentMediaType(MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32)?,
                );
                chosen_pix = pix;
                break;
            }
        }
        let mut actual_dec_v =
            actual_dec_v.ok_or_else(|| anyhow!("Failed to set decoded video pixel format"))?;

        let (src_a_idx, src_v_idx) = find_source_stream_indices(&reader);
        let src_v_idx = src_v_idx.ok_or_else(|| anyhow!("Could not locate video stream index"))?;

        // 2. Create native Microsoft ASF SinkWriter (.wmv)
        let mut attrs_opt: Option<IMFAttributes> = None;
        MFCreateAttributes(&mut attrs_opt, 2)?;
        let attrs = attrs_opt.ok_or_else(|| anyhow!("MFCreateAttributes returned null"))?;
        attrs.SetGUID(&MF_TRANSCODE_CONTAINERTYPE, &MFTranscodeContainerType_ASF)?;
        attrs.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 0)?;

        let writer: IMFSinkWriter =
            MFCreateSinkWriterFromURL(&out_url, None, &attrs).with_context(|| {
                format!(
                    "MFCreateSinkWriterFromURL failed for '{}'",
                    output.display()
                )
            })?;

        // Stream 0: Audio (matching Kirikiri Z / Windows Media SDK canonical order: Audio=0, Video=1)
        let dst_a_idx = if let Some(ref out_a) = out_a_opt {
            Some(writer.AddStream(out_a).context("Failed to add WMA audio stream")?)
        } else {
            None
        };

        // Stream 1 (or 0 if video-only): Video — WMV3 (Windows Media Video 9 Main Profile)
        let out_v = MFCreateMediaType()?;
        out_v.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        out_v.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_WMV3)?;
        out_v.SetUINT32(&MF_MT_AVG_BITRATE, cfg.video_bitrate)?;
        out_v.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        out_v.SetUINT64(&MF_MT_FRAME_SIZE, frame_size)?;
        out_v.SetUINT64(&MF_MT_FRAME_RATE, frame_rate)?;
        out_v.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_u64(1, 1))?;
        let dst_v_idx = writer
            .AddStream(&out_v)
            .context("Failed to add WMV3 video stream (check wmvencod.dll)")?;

        // Connect SinkWriter input media types
        if let (Some(da), Some(dec_a)) = (dst_a_idx, actual_dec_a.as_ref()) {
            writer
                .SetInputMediaType(da, dec_a, None)
                .context("Failed to set PCM audio input type on SinkWriter")?;
        }

        if writer.SetInputMediaType(dst_v_idx, &actual_dec_v, None).is_err() {
            let mut connected = false;
            for pix in cands {
                if pix == chosen_pix {
                    continue;
                }
                let dec_v = MFCreateMediaType()?;
                dec_v.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
                dec_v.SetGUID(&MF_MT_SUBTYPE, &pix)?;
                if reader
                    .SetCurrentMediaType(MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32, None, &dec_v)
                    .is_ok()
                {
                    let cur_v = reader
                        .GetCurrentMediaType(MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32)?;
                    if writer.SetInputMediaType(dst_v_idx, &cur_v, None).is_ok() {
                        actual_dec_v = cur_v;
                        chosen_pix = pix;
                        connected = true;
                        break;
                    }
                }
            }
            if !connected {
                let _ = actual_dec_v;
                bail!("WMV3 encoder rejected all decoded pixel formats (YUY2, RGB32, NV12)");
            }
        }

        if !cfg.quiet {
            let fps_f = if fps_den > 0 {
                fps_num as f64 / fps_den as f64
            } else {
                0.0
            };
            let dur_str = match total_dur_100ns {
                Some(d) => format!("{:.2}s", d as f64 / 1e7),
                None => "unknown".to_string(),
            };
            println!(
                "  Source : {}x{} @ {:.3} fps ({}/{}) | duration: {} | decode: {}",
                width,
                height,
                fps_f,
                fps_num,
                fps_den,
                dur_str,
                pix_name(chosen_pix)
            );
            let audio_desc = match (dst_a_idx, cfg.audio_codec) {
                (Some(_), AudioCodec::WmaPro) => format!(
                    "WMAPro (0x0162) {} kbps, {} Hz, {}ch",
                    actual_audio_bps / 1000,
                    cfg.sample_rate,
                    cfg.channels
                ),
                (Some(_), AudioCodec::WmaV2) => format!(
                    "WMAv2 (0x0161) {} kbps, {} Hz, {}ch",
                    actual_audio_bps / 1000,
                    cfg.sample_rate,
                    cfg.channels
                ),
                _ => "none (video-only)".to_string(),
            };
            println!(
                "  Output : WMV3 (Main) {:.2} Mbps | Audio: {}",
                cfg.video_bitrate as f64 / 1_000_000.0,
                audio_desc
            );
        }

        // 3. Pump samples
        writer.BeginWriting().context("IMFSinkWriter::BeginWriting failed")?;

        let mut video_frames: u64 = 0;
        let mut audio_samples: u64 = 0;
        let mut v_done = false;
        let mut a_done = dst_a_idx.is_none() || src_a_idx.is_none();

        let started = Instant::now();
        let mut last_print = Instant::now();

        while !(v_done && a_done) {
            let mut actual_idx: u32 = 0;
            let mut flags: u32 = 0;
            let mut ts: i64 = 0;
            let mut sample: Option<IMFSample> = None;

            reader
                .ReadSample(
                    MF_SOURCE_READER_ANY_STREAM.0 as u32,
                    0,
                    Some(&mut actual_idx),
                    Some(&mut flags),
                    Some(&mut ts),
                    Some(&mut sample),
                )
                .context("IMFSourceReader::ReadSample failed")?;

            if (flags & (MF_SOURCE_READERF_ENDOFSTREAM.0 as u32)) != 0 {
                if actual_idx == src_v_idx {
                    v_done = true;
                } else if Some(actual_idx) == src_a_idx {
                    a_done = true;
                }
            }

            if let Some(smp) = sample {
                if actual_idx == src_v_idx {
                    writer
                        .WriteSample(dst_v_idx, &smp)
                        .context("IMFSinkWriter::WriteSample (video) failed")?;
                    video_frames += 1;

                    if !cfg.quiet && last_print.elapsed().as_millis() >= 250 {
                        let elapsed = started.elapsed().as_secs_f64().max(0.001);
                        let enc_fps = video_frames as f64 / elapsed;
                        let pos_s = ts.max(0) as f64 / 1e7;
                        if let Some(tot) = total_dur_100ns.filter(|&d| d > 0) {
                            let tot_s = tot as f64 / 1e7;
                            let pct = (pos_s / tot_s * 100.0).clamp(0.0, 100.0);
                            let eta = if pos_s > 0.2 {
                                (tot_s - pos_s).max(0.0) / (pos_s / elapsed)
                            } else {
                                0.0
                            };
                            print!(
                                "\r  Encoding: {:5.1}% | {:6} frames | {:6.1}s/{:.1}s | {:5.1} fps | ETA {:5.1}s   ",
                                pct, video_frames, pos_s, tot_s, enc_fps, eta
                            );
                        } else {
                            print!(
                                "\r  Encoding: {:6} frames | {:6.1}s | {:5.1} fps   ",
                                video_frames, pos_s, enc_fps
                            );
                        }
                        let _ = io::stdout().flush();
                        last_print = Instant::now();
                    }
                } else if Some(actual_idx) == src_a_idx {
                    if let Some(da) = dst_a_idx {
                        writer
                            .WriteSample(da, &smp)
                            .context("IMFSinkWriter::WriteSample (audio) failed")?;
                        audio_samples += 1;
                    }
                }
            }
        }

        if !cfg.quiet {
            println!();
            println!("  Finalizing ASF container & index...");
        }
        writer.Finalize().context("IMFSinkWriter::Finalize failed")?;

        let elapsed_secs = started.elapsed().as_secs_f64();
        let output_bytes = std::fs::metadata(output).map(|m| m.len()).unwrap_or(0);

        Ok(EncodeReport {
            width,
            height,
            fps_num,
            fps_den,
            video_frames,
            audio_samples,
            has_audio: dst_a_idx.is_some(),
            audio_bitrate_actual: actual_audio_bps,
            elapsed_secs,
            output_bytes,
        })
    }
}
