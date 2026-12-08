# WeeMVi3Encoder

Native Windows WMV3 (Windows Media Video 9 Main Profile) + WMAPro/WMAv2 encoder written in Rust using Windows Media Foundation (`wmvencod.dll` and `wmadmoe.dll`).

FFmpeg cannot encode `WMV3`, and its `Lavf` ASF muxer produces `WMV2` headers that often break playback or display a black screen in older Windows visual novel engines such as Kirikiri Z (`krmovie.dll`). WeeMVi3Encoder calls Microsoft's built-in Media Foundation `IMFSinkWriter` directly so output files match standard Windows Media ASF streams (Stream 0 Audio, Stream 1 Video, `WMV3` Main Profile, `StreamBitrateProps`, and `SimpleIndex`).

## Requirements

- Windows 10/11 (with standard `mfplat.dll`, `mfreadwrite.dll`, `wmvencod.dll`, and `wmadmoe.dll`)
- Optional: `ffmpeg` on `PATH` if you want to burn subtitles (`--sub`), resize (`--size`), or feed containers Media Foundation doesn't read natively (`.mkv`, `.webm`, `.ogv`).

## Build

```powershell
cargo build --release
```

Output binary: `target/release/WeeMVi3Encoder.exe`.

## Usage

```powershell
# Direct encode (outputs input_wmv3.wmv next to input)
WeeMVi3Encoder.exe input.mp4

# Explicit output and bitrate
WeeMVi3Encoder.exe input.mp4 output.wmv -b 7500k -a wmapro --audio-bitrate 256k

# Burn ASS subtitles with custom game fonts before encoding to WMV3
WeeMVi3Encoder.exe ed2_en.wmv ed2_id.wmv --sub ed2_id.ass --fonts-dir data/font -b 7500k

# Use WMAv2 (0x0161) instead of WMAPro (0x0162)
WeeMVi3Encoder.exe input.mp4 output.wmv -a wmav2 --audio-bitrate 192k

# List WMA output profiles installed on your PC
WeeMVi3Encoder.exe --list-audio-types
```

You can also drag and drop a video file directly onto `WeeMVi3Encoder.exe` in Explorer to encode `<name>_wmv3.wmv` in the same folder.

## Notes

- Decoded video frames default to packed `YUY2` (`--pix-fmt yuy2`) instead of planar `IYUV` to avoid the 1080-vs-1088 H.264 chroma-plane stride shift bug in `wmvencod.dll`.
- When packing `.wmv` files into a Kirikiri `.xp3` archive, store them uncompressed (`store`) so `krmovie.dll` can stream and seek cleanly.
