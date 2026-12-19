//! Library interface for `grav1synth`: film-grain analysis and bitstream editing.
//!
//! The command-line binary in `main.rs` is a thin wrapper over [`analyze`],
//! [`apply`] and [`remove`]. Embedding applications (e.g. `shot-encoder grain`) should
//! call those entry points directly instead of shelling out to the binary.
//!
//! Decoding, demuxing and muxing are done by the `ffmpeg`/`ffprobe` executables, started
//! through a [`tools::Launcher`] the caller provides ([`tools::StdLauncher`] runs them from
//! `PATH`).
//!
//! [`analyze`] diffs an untouched source video against a denoised copy and
//! writes a `filmgrn1` grain table. [`apply`] writes grain metadata from a
//! table file, a built-in preset, or generated photon noise into an AV1 or
//! HEVC bitstream without re-encoding.

pub mod filters;
pub mod hevc;
pub mod misc;
pub mod nut;
pub mod parser;
pub mod presets;
pub mod profile;
pub mod reader;
pub mod tools;

use std::{
    fs::{File, read_to_string},
    io::{BufWriter, Write, stderr},
    num::NonZeroU8,
    path::PathBuf,
    sync::mpsc::sync_channel,
    time::Duration,
};

use anyhow::{Result, anyhow, bail};
use av1_grain::{
    DiffGenerator, TransferFunction, generate_photon_noise_params, parse_grain_table,
    v_frame::{frame::Frame, pixel::Pixel},
};
use crossterm::tty::IsTty;
use indicatif::{HumanDuration, ProgressBar, ProgressDrawTarget, ProgressState, ProgressStyle};
use log::{debug, info, warn};
use parser::grain::FilmGrainParams;
use rayon::ThreadPoolBuilder;
use v_frame_05::pixel::Pixel as Pixel05;

use crate::{
    filters::FilterChain,
    parser::{BitstreamParser, FrameClock},
    reader::BitstreamReader,
    tools::{Launcher, MediaInfo, PacketReader, Remuxer, frame_count, probe},
};

/// A single timestamped run of identical grain parameters, as stored in a
/// `filmgrn1` grain table.
#[derive(Debug, Clone)]
pub struct GrainTableSegment {
    /// Start of the segment, in 100ns units.
    pub start_time: u64,
    /// End of the segment, in 100ns units.
    pub end_time: u64,
    /// Grain parameters applied to the whole segment.
    pub grain_params: FilmGrainParams,
}

impl From<av1_grain::GrainTableSegment> for GrainTableSegment {
    fn from(data: av1_grain::GrainTableSegment) -> Self {
        GrainTableSegment {
            start_time: data.start_time,
            end_time: data.end_time,
            grain_params: data.into(),
        }
    }
}

/// Options for [`analyze`].
#[derive(Debug, Clone)]
pub struct AnalyzeOptions {
    /// The untouched source file.
    pub source: PathBuf,
    /// The denoised version of the source file.
    pub denoised: PathBuf,
    /// The path to write the output film grain table to.
    pub output: PathBuf,
    /// Overwrite the output file if it exists. When `false` and the output
    /// exists, [`analyze`] returns an error instead of prompting.
    pub overwrite: bool,
    /// A semicolon-separated list of filters to apply to the source before
    /// running the diff (e.g. `"crop:top=42,left=64;resize:width=1920,height=1080"`).
    pub filters: Option<String>,
    /// Number of Rayon worker threads for grain analysis. `None` keeps the
    /// default global pool. A pool that is already initialized is left as-is.
    pub threads: Option<usize>,
    /// A caller-owned bar to advance once per analyzed frame. The caller sets its length and
    /// draw target. `None` draws grav1synth's own bar on a terminal stderr.
    pub progress: Option<ProgressBar>,
    /// Frame indices where shots start. The table then gets one segment per shot; `None`
    /// splits segments where the measured noise changes.
    pub shot_starts: Option<Vec<usize>>,
    /// Taste controls applied to the estimated table before it is written.
    pub shaping: Shaping,
}

/// Outcome of [`analyze`].
#[derive(Debug, Clone, Copy)]
pub struct AnalyzeReport {
    /// Number of frame pairs the grain table was computed from.
    pub frames: usize,
    /// Number of segments in the written table.
    pub segments: usize,
    /// Frames that gave no noise estimate (too few flat blocks); their segment uses the
    /// estimate from its other frames.
    pub frames_without_estimate: usize,
}

/// Taste controls for a grain table. The default changes nothing.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Shaping {
    /// Drop colour grain: only luma gets grain.
    pub luma_only: bool,
    /// Fade grain above 8-bit level `start` down to a quarter of its strength at `end`.
    pub highlight_rolloff: Option<(u8, u8)>,
    /// Drop the AR shaping filter, giving uncorrelated (finest) grain.
    pub no_shaping: bool,
}

/// AV1 with 4:2:0 forbids scaling points on one chroma plane only; decoders reject such frame
/// headers.
fn check_chroma_pairs(segments: &[GrainTableSegment]) -> Result<()> {
    if let Some(segment) = segments.iter().find(|segment| {
        let params = &segment.grain_params;
        !params.chroma_scaling_from_luma
            && params.scaling_points_cb.is_empty() != params.scaling_points_cr.is_empty()
    }) {
        bail!(
            "grain table segment at {:.3} s has scaling points on only one chroma plane, which AV1              does not allow for 4:2:0 video; re-run analyze, or apply with luma_only",
            segment.start_time as f64 / 1e7
        );
    }
    Ok(())
}

/// Grain strength left at and above the highlight roll-off end.
const ROLLOFF_FLOOR: f64 = 0.25;

/// Apply `shaping` to every segment of a grain table.
pub fn shape_segments(segments: &mut [GrainTableSegment], shaping: &Shaping) {
    for params in segments.iter_mut().map(|segment| &mut segment.grain_params) {
        if shaping.luma_only {
            params.scaling_points_cb.clear();
            params.scaling_points_cr.clear();
            params.chroma_scaling_from_luma = false;
        }
        if let Some((start, end)) = shaping.highlight_rolloff {
            roll_off(&mut params.scaling_points_y, start, end);
            roll_off(&mut params.scaling_points_cb, start, end);
            roll_off(&mut params.scaling_points_cr, start, end);
        }
        if shaping.no_shaping {
            params.ar_coeff_lag = 0;
            params.ar_coeffs_y.clear();
            // Chroma keeps only its last coefficient, the correlation with luma.
            for coeffs in [&mut params.ar_coeffs_cb, &mut params.ar_coeffs_cr] {
                let luma_corr = coeffs.last().copied().unwrap_or(0);
                coeffs.clear();
                coeffs.push(luma_corr);
            }
        }
    }
}

/// Scale a piecewise-linear scaling function by a gain that is 1 up to `start` and falls
/// linearly to [`ROLLOFF_FLOOR`] at `end`. `start` and `end` become points (when there is
/// room), so the faded curve keeps its shape between them.
fn roll_off<const N: usize>(points: &mut arrayvec::ArrayVec<[u8; 2], N>, start: u8, end: u8) {
    let Some((&first, &last)) = points.first().zip(points.last()) else {
        return;
    };
    let value_at = |x: u8| -> f64 {
        if x <= first[0] {
            return f64::from(first[1]);
        }
        points
            .windows(2)
            .find(|pair| x <= pair[1][0])
            .map_or(f64::from(last[1]), |pair| {
                let (x0, y0) = (f64::from(pair[0][0]), f64::from(pair[0][1]));
                let (x1, y1) = (f64::from(pair[1][0]), f64::from(pair[1][1]));
                y0 + (y1 - y0) * (f64::from(x) - x0) / (x1 - x0).max(1.0)
            })
    };
    let gain = |x: u8| -> f64 {
        if x <= start {
            1.0
        } else if x >= end {
            ROLLOFF_FLOOR
        } else {
            1.0 - (1.0 - ROLLOFF_FLOOR) * f64::from(x - start) / f64::from(end - start)
        }
    };
    let mut xs: Vec<u8> = points.iter().map(|point| point[0]).collect();
    for x in [start, end] {
        if xs.len() < N && !xs.contains(&x) {
            xs.push(x);
        }
    }
    xs.sort_unstable();
    let faded: Vec<[u8; 2]> = xs
        .into_iter()
        .map(|x| [x, (value_at(x) * gain(x)).round() as u8])
        .collect();
    points.clear();
    points.extend(faded);
}

/// Generate a film grain table by diffing a source video against a denoised copy.
///
/// This produces the most accurate grain table because it measures the actual
/// noise present in the source rather than estimating it.
///
/// Unlike the CLI, this never prompts: an existing output without
/// `overwrite` is an error, and identical input paths are an error.
///
/// # Errors
/// Returns invalid options, ffmpeg/ffprobe failures, decode errors and write errors.
pub fn analyze(opts: &AnalyzeOptions, launcher: &dyn Launcher) -> Result<AnalyzeReport> {
    if opts.source == opts.output || opts.denoised == opts.output {
        bail!("Input and output paths are the same, which would overwrite an input");
    }

    if opts.source == opts.denoised {
        bail!("Source and denoised paths are the same, which would compute an empty diff");
    }

    let filters = match &opts.filters {
        Some(f) => Some(FilterChain::new(f).map_err(|e| anyhow!("Invalid filter chain: {e}"))?),
        None => None,
    };

    if let Some(threads) = opts.threads {
        if threads == 0 {
            bail!("Thread count must be greater than zero");
        }
        // A process-wide Rayon pool can only be initialized once; a pool that
        // already exists (e.g. from an earlier call in the same process) wins.
        let _ = ThreadPoolBuilder::new().num_threads(threads).build_global();
    }

    if opts.output.exists() && !opts.overwrite {
        bail!(
            "Output file {} exists and overwriting was not requested",
            opts.output.to_string_lossy()
        );
    }

    let progress = if let Some(progress) = &opts.progress {
        progress.clone()
    } else if stderr().is_tty() {
        let frame_count = frame_count(launcher, &opts.source).ok();
        let pb = frame_count.map_or_else(
            || ProgressBar::new(0).with_style(spinner_style()),
            |frame_count| ProgressBar::new(frame_count as u64).with_style(pretty_progress_style()),
        );
        pb.set_draw_target(ProgressDrawTarget::stderr());
        pb.enable_steady_tick(Duration::from_millis(100));
        pb.reset();
        pb.reset_eta();
        pb.reset_elapsed();
        pb.set_position(0);
        pb
    } else {
        ProgressBar::hidden()
    };

    // A crop-only chain runs in the source's ffmpeg: no full frame crosses the pipe and no copy
    // follows (shot-encoder #432).
    let decoder_crop = filters.as_ref().and_then(FilterChain::as_crop);
    let filters = filters.filter(|_| decoder_crop.is_none());
    let source_reader = BitstreamReader::open_cropped(launcher, &opts.source, decoder_crop)?;
    let denoised_reader = BitstreamReader::open(launcher, &opts.denoised)?;
    let frame_rate = source_reader.get_video_details().frame_rate;
    let source_bd = source_reader.get_video_details().bit_depth;
    let denoised_bd = denoised_reader.get_video_details().bit_depth;
    // Only 8-bit pairs take the 8-bit fast path: av1-grain estimates from 10-bit samples, and
    // rounding a 10-bit source to 8 bits first biases faint grain (shot-encoder #428).
    let can_preconvert_to_u8 = source_bd == 8
        && denoised_bd == 8
        && filters.as_ref().is_none_or(FilterChain::is_crop_only);
    let mut differ = DiffGenerator::new(
        num_rational::Rational64::new(
            i64::from(*frame_rate.numer()),
            i64::from(*frame_rate.denom()),
        ),
        source_bd,
        denoised_bd,
    );
    if let Some(shot_starts) = &opts.shot_starts {
        differ.set_boundaries(shot_starts.clone());
    }
    let non_zero_source_bd =
        NonZeroU8::new(source_bd as u8).ok_or_else(|| anyhow!("bd should not be 0"))?;

    let frames = profile::time(
        profile::MetricId::DiffFramePairsTotal,
        || -> Result<usize> {
            if can_preconvert_to_u8 {
                return diff_frame_pairs_preconverted_u8(
                    source_reader,
                    denoised_reader,
                    filters,
                    &mut differ,
                    &progress,
                );
            }

            match (source_bd, denoised_bd) {
                (8, 8) => diff_frame_pairs::<u8, u8>(
                    source_reader,
                    denoised_reader,
                    non_zero_source_bd,
                    filters,
                    &mut differ,
                    &progress,
                ),
                (8, 9..=16) => diff_frame_pairs::<u8, u16>(
                    source_reader,
                    denoised_reader,
                    non_zero_source_bd,
                    filters,
                    &mut differ,
                    &progress,
                ),
                (9..=16, 8) => diff_frame_pairs::<u16, u8>(
                    source_reader,
                    denoised_reader,
                    non_zero_source_bd,
                    filters,
                    &mut differ,
                    &progress,
                ),
                (9..=16, 9..=16) => diff_frame_pairs::<u16, u16>(
                    source_reader,
                    denoised_reader,
                    non_zero_source_bd,
                    filters,
                    &mut differ,
                    &progress,
                ),
                _ => {
                    bail!("Bit depths not between 8-16 are not currently supported");
                }
            }
        },
    )?;
    progress.finish_using_style();

    let frames_without_estimate = differ.frames_without_estimate();
    let mut grain_tables: Vec<GrainTableSegment> =
        profile::time(profile::MetricId::DifferFinish, || differ.finish())
            .into_iter()
            .map(Into::into)
            .collect();
    shape_segments(&mut grain_tables, &opts.shaping);
    profile::time(profile::MetricId::OutputWrite, || -> Result<()> {
        let mut output_file = BufWriter::new(File::create(&opts.output)?);
        writeln!(&mut output_file, "filmgrn1")?;
        for segment in &grain_tables {
            write_film_grain_segment(segment, &mut output_file)?;
        }
        output_file.flush()?;
        Ok(())
    })?;
    profile::print_report();
    info!("Computed diff for {frames} frames");
    info!(
        "Done, wrote output file to {}",
        opts.output.to_string_lossy()
    );
    if frames_without_estimate > 0 {
        warn!("{frames_without_estimate} of {frames} frames gave no noise estimate");
    }
    Ok(AnalyzeReport {
        frames,
        segments: grain_tables.len(),
        frames_without_estimate,
    })
}

/// Where the grain applied by [`apply`] comes from.
#[derive(Debug, Clone)]
pub enum GrainSource {
    /// Path to a `filmgrn1` grain table file.
    TableFile(PathBuf),
    /// Name of a built-in film stock preset (case-insensitive).
    Preset(String),
    /// Photon-noise-based grain generated for the input video.
    PhotonNoise(PhotonNoiseOptions),
}

/// Options for photon-noise grain generation in [`apply`].
#[derive(Debug, Clone, Copy)]
pub struct PhotonNoiseOptions {
    /// ISO strength (1–4294967295; 100–6400 recommended).
    pub iso: u32,
    /// Apply grain to chroma planes as well as luma.
    pub chroma: bool,
}

/// Options for [`apply`].
#[derive(Debug, Clone)]
pub struct ApplyOptions {
    /// The AV1 or HEVC file to apply grain to.
    pub input: PathBuf,
    /// The path to write the grain-synthed file to.
    pub output: PathBuf,
    /// Overwrite the output file if it exists. When `false` and the output
    /// exists, [`apply`] returns an error instead of prompting.
    pub overwrite: bool,
    /// Where the grain comes from.
    pub source: GrainSource,
    /// Overwrite grain metadata already present in the input. Without this,
    /// inputs that already carry grain are skipped and reported.
    pub replace: bool,
    /// Taste controls applied to the grain before it is written.
    pub shaping: Shaping,
}

/// Outcome of [`apply`].
#[derive(Debug, Clone, Copy)]
pub struct ApplyReport {
    /// `true` when the input already carried grain and `replace` was `false`,
    /// so nothing was written.
    pub skipped_existing: bool,
}

/// Apply film grain to an AV1 or HEVC video and write the result to `output`.
///
/// The bitstream is edited in place — no re-encoding happens. For AV1 inputs
/// this edits film grain headers; for HEVC inputs it injects x265-compatible
/// AFGS1 prefix SEI messages.
///
/// Unlike the CLI, this never prompts: an existing output without
/// `overwrite` is an error, and identical input/output paths are an error.
///
/// # Errors
/// Returns invalid options, unreadable grain sources, ffmpeg/ffprobe failures, parse errors
/// and write errors.
pub fn apply(opts: &ApplyOptions, launcher: &dyn Launcher) -> Result<ApplyReport> {
    if opts.input == opts.output {
        bail!("Input and output paths are the same, which would overwrite the input");
    }

    if opts.output.exists() && !opts.overwrite {
        bail!(
            "Output file {} exists and overwriting was not requested",
            opts.output.to_string_lossy()
        );
    }

    let info = probe(launcher, &opts.input)?;
    let is_hevc = info.codec == "hevc";

    if !is_hevc {
        // Check whether the input already carries AV1 film grain headers.
        // We only need to read the Sequence Header OBU (always in the first video packet)
        // to check the film_grain_params_present flag, so this is effectively instant.
        let mut packets = PacketReader::open(launcher, &opts.input, &info)?;
        let has_existing_grain = BitstreamParser::new().film_grain_params_present(&mut packets)?;
        packets.stop();

        if has_existing_grain && !opts.replace {
            info!(
                "Skipped: grain headers already exist in this file. Re-run with replace \
                 enabled to replace the existing grain headers."
            );
            return Ok(ApplyReport {
                skipped_existing: true,
            });
        }
    }

    // Build the grain segments from whichever source was provided.
    let new_grain = match &opts.source {
        GrainSource::TableFile(grain_path) => {
            let grain_data = read_to_string(grain_path)?;
            let new_headers = parse_grain_table(&grain_data)?;
            Some(
                new_headers
                    .into_iter()
                    .map(|h| h.into())
                    .collect::<Vec<_>>(),
            )
        }
        GrainSource::Preset(preset_name) => {
            let grain_data = presets::get_preset(preset_name).ok_or_else(|| {
                // Enumerate valid names: standalones + format bases + format+suffix combos.
                let mut known: Vec<String> = presets::STANDALONE_PRESETS
                    .iter()
                    .map(|p| p.name.to_string())
                    .collect();
                for fp in presets::FORMAT_PRESETS {
                    known.push(fp.name.to_string());
                    for stock in &presets::FILM_STOCKS[1..] {
                        known.push(format!("{}{}", fp.name, stock.suffix));
                    }
                }
                anyhow!(
                    "Unknown preset '{preset_name}'. Valid presets are:\n  {}",
                    known.join(", ")
                )
            })?;
            let new_headers = parse_grain_table(grain_data)?;
            Some(
                new_headers
                    .into_iter()
                    .map(|h| h.into())
                    .collect::<Vec<_>>(),
            )
        }
        GrainSource::PhotonNoise(noise) => {
            let grain_data = generate_photon_noise_params(
                0,
                u64::MAX,
                av1_grain::NoiseGenArgs {
                    iso_setting: noise.iso,
                    width: info.width as u32,
                    height: info.height as u32,
                    transfer_function: match info.color_transfer.as_str() {
                        "smpte2084" => TransferFunction::SMPTE2084,
                        "arib-std-b67" => TransferFunction::HLG,
                        _ => TransferFunction::BT1886,
                    },
                    chroma_grain: noise.chroma,
                    full_range: info.color_range == "pc",
                    random_seed: None,
                },
            );
            Some(vec![grain_data.into()])
        }
    };

    let mut new_grain = new_grain;
    if let Some(segments) = &mut new_grain {
        shape_segments(segments, &opts.shaping);
        if !is_hevc && info.pix_fmt.contains("420") {
            check_chroma_pairs(segments)?;
        }
    }

    if is_hevc {
        if !opts.replace && hevc::has_hevc_grain(launcher, &opts.input, &info)? {
            info!(
                "Skipped: HEVC stream already contains x265 AFGS1 SEI. Re-run with replace \
                 enabled to replace the existing grain SEI."
            );
            return Ok(ApplyReport {
                skipped_existing: true,
            });
        }
        hevc::modify_hevc_grain(
            launcher,
            &opts.input,
            &opts.output,
            &info,
            new_grain.as_deref(),
            opts.replace,
        )?;
        info!(
            "Done, wrote output file to {}",
            opts.output.to_string_lossy()
        );
        return Ok(ApplyReport {
            skipped_existing: false,
        });
    }

    modify_av1_grain(launcher, &opts.input, &opts.output, &info, new_grain)?;

    info!(
        "Done, wrote output file to {}",
        opts.output.to_string_lossy()
    );
    Ok(ApplyReport {
        skipped_existing: false,
    })
}

/// Strip all supported film grain synthesis from an AV1 or HEVC video.
///
/// # Errors
/// Returns identical paths, ffmpeg/ffprobe failures, parse errors and write errors.
pub fn remove(
    launcher: &dyn Launcher,
    input: &std::path::Path,
    output: &std::path::Path,
) -> Result<()> {
    if input == output {
        bail!("Input and output paths are the same, which would overwrite the input");
    }
    let info = probe(launcher, input)?;
    if info.codec == "hevc" {
        hevc::modify_hevc_grain(launcher, input, output, &info, None, true)
    } else {
        modify_av1_grain(launcher, input, output, &info, None)
    }
}

/// Rewrite the film grain headers of an AV1 video to `grain` (`None` removes grain) and
/// remux the result with the input's other streams.
///
/// # Errors
/// Returns ffmpeg/ffprobe failures, parse errors and write errors.
pub fn modify_av1_grain(
    launcher: &dyn Launcher,
    input: &std::path::Path,
    output: &std::path::Path,
    info: &MediaInfo,
    grain: Option<Vec<GrainTableSegment>>,
) -> Result<()> {
    let reader = PacketReader::open(launcher, input, info)?;
    let timing = reader.timing(info.has_b_frames);
    let mut remuxer = Remuxer::start(launcher, input, output, info, &timing)?;
    let mut parser = BitstreamParser::with_grain(grain);
    let mut extradata = None;
    let mut clock = FrameClock::new(info.time_base, info.r_frame_rate);
    for packet in reader {
        let mut packet = packet?;
        let packet_ts = clock.grain_ts(packet.pts.unwrap_or_default());
        packet.data = parser.modify_packet(&packet.data, packet_ts)?;
        let extradata = extradata
            .get_or_insert_with(|| av1c_with_sequence_header(&info.extradata, &packet.data));
        remuxer.write(info, extradata, &packet)?;
    }
    remuxer.finish()
}

/// The AV1 codec configuration record (MP4 `av1C`, Matroska `CodecPrivate`: 4 header bytes
/// then configOBUs) with its sequence header replaced by the one in `packet`, so the
/// container's `film_grain_params_present` matches the rewritten bitstream. Returns `av1c`
/// unchanged when either side has no sequence header to swap.
fn av1c_with_sequence_header(av1c: &[u8], packet: &[u8]) -> Vec<u8> {
    const OBU_SEQUENCE_HEADER: u8 = 1;
    // Each OBU as (type, bytes); `None` when an OBU has no size field and cannot be delimited.
    fn obus(mut data: &[u8]) -> Option<Vec<(u8, &[u8])>> {
        let mut out = Vec::new();
        while let Some(&header) = data.first() {
            let start = if header & 0x04 == 0 { 1 } else { 2 };
            if header & 0x02 == 0 {
                return None;
            }
            let (mut size, mut len) = (0usize, 0);
            loop {
                let byte = *data.get(start + len)?;
                size |= usize::from(byte & 0x7f) << (7 * len);
                len += 1;
                if byte & 0x80 == 0 || len == 8 {
                    break;
                }
            }
            let end = (start + len).checked_add(size)?;
            out.push(((header >> 3) & 0x0f, data.get(..end)?));
            data = &data[end..];
        }
        Some(out)
    }

    let new_sequence_header = obus(packet)
        .and_then(|o| o.into_iter().find(|(t, _)| *t == OBU_SEQUENCE_HEADER))
        .map(|(_, bytes)| bytes);
    let (Some(new_sequence_header), Some(config_obus)) =
        (new_sequence_header, av1c.get(4..).and_then(obus))
    else {
        return av1c.to_vec();
    };
    let grain_flag = |obu: &[u8]| {
        BitstreamParser::new()
            .film_grain_params_present([Ok(tools::Packet {
                data: obu.to_vec(),
                pts: None,
                dts: None,
                duration: 0,
                key: true,
            })])
            .ok()
    };
    // Encoders may write av1C's sequence header with other fields than the in-band one, so
    // only swap it when the grain flag really changed.
    let old_flag = config_obus
        .iter()
        .find(|(t, _)| *t == OBU_SEQUENCE_HEADER)
        .and_then(|(_, bytes)| grain_flag(bytes));
    match (old_flag, grain_flag(new_sequence_header)) {
        (Some(old), Some(new)) if old != new => {}
        _ => return av1c.to_vec(),
    }
    let mut out = av1c[..4].to_vec();
    for (obu_type, bytes) in config_obus {
        out.extend_from_slice(if obu_type == OBU_SEQUENCE_HEADER {
            new_sequence_header
        } else {
            bytes
        });
    }
    out
}

const PROGRESS_CHARS: &str = "█▉▊▋▌▍▎▏  ";
const INDICATIF_PROGRESS_TEMPLATE: &str = if cfg!(windows) {
    // Do not use a spinner on Windows since the default console cannot display
    // the characters used for the spinner
    "{elapsed_precise:.bold} ▕{wide_bar:.blue/white.dim}▏ {percent:.bold}  {pos} ({fps:.bold}, eta {fixed_eta}{msg})"
} else {
    "{spinner:.green.bold} {elapsed_precise:.bold} ▕{wide_bar:.blue/white.dim}▏ {percent:.bold}  {pos} ({fps:.bold}, eta {fixed_eta}{msg})"
};
const INDICATIF_SPINNER_TEMPLATE: &str = if cfg!(windows) {
    // Do not use a spinner on Windows since the default console cannot display
    // the characters used for the spinner
    "{elapsed_precise:.bold} [{wide_bar:.blue/white.dim}]  {pos} frames ({fps:.bold})"
} else {
    "{spinner:.green.bold} [{wide_bar:.blue/white.dim}]  {pos} frames ({fps:.bold})"
};

fn pretty_progress_style() -> ProgressStyle {
    ProgressStyle::default_bar()
        .template(INDICATIF_PROGRESS_TEMPLATE)
        .unwrap()
        .with_key(
            "fps",
            |state: &ProgressState, w: &mut dyn std::fmt::Write| {
                if state.pos() == 0 || state.elapsed().as_secs_f32() < f32::EPSILON {
                    write!(w, "0 fps").unwrap();
                } else {
                    let fps = state.pos() as f32 / state.elapsed().as_secs_f32();
                    if fps < 1.0 {
                        write!(w, "{:.2} s/fr", 1.0 / fps).unwrap();
                    } else {
                        write!(w, "{fps:.2} fps").unwrap();
                    }
                }
            },
        )
        .with_key(
            "fixed_eta",
            |state: &ProgressState, w: &mut dyn std::fmt::Write| {
                if state.pos() == 0 || state.elapsed().as_secs_f32() < f32::EPSILON {
                    write!(w, "unknown").unwrap();
                } else {
                    let spf = state.elapsed().as_secs_f32() / state.pos() as f32;
                    let remaining = state.len().unwrap_or(0) - state.pos();
                    write!(
                        w,
                        "{:#}",
                        HumanDuration(Duration::from_secs_f32(spf * remaining as f32))
                    )
                    .unwrap();
                }
            },
        )
        .with_key(
            "pos",
            |state: &ProgressState, w: &mut dyn std::fmt::Write| {
                write!(w, "{}/{}", state.pos(), state.len().unwrap_or(0)).unwrap();
            },
        )
        .with_key(
            "percent",
            |state: &ProgressState, w: &mut dyn std::fmt::Write| {
                write!(w, "{:>3.0}%", state.fraction() * 100_f32).unwrap();
            },
        )
        .progress_chars(PROGRESS_CHARS)
}

fn spinner_style() -> ProgressStyle {
    ProgressStyle::default_spinner()
        .template(INDICATIF_SPINNER_TEMPLATE)
        .unwrap()
        .with_key(
            "fps",
            |state: &ProgressState, w: &mut dyn std::fmt::Write| {
                if state.pos() == 0 || state.elapsed().as_secs_f32() < f32::EPSILON {
                    write!(w, "0 fps").unwrap();
                } else {
                    let fps = state.pos() as f32 / state.elapsed().as_secs_f32();
                    if fps < 1.0 {
                        write!(w, "{:.2} s/fr", 1.0 / fps).unwrap();
                    } else {
                        write!(w, "{fps:.2} fps").unwrap();
                    }
                }
            },
        )
        .with_key(
            "pos",
            |state: &ProgressState, w: &mut dyn std::fmt::Write| {
                write!(w, "{}", state.pos()).unwrap();
            },
        )
        .progress_chars(PROGRESS_CHARS)
}

#[allow(clippy::type_complexity)]
fn diff_frame_pairs<T: Pixel + Pixel05 + Send + 'static, U: Pixel + Pixel05 + Send + 'static>(
    mut source_reader: BitstreamReader,
    mut denoised_reader: BitstreamReader,
    source_bd: NonZeroU8,
    filters: Option<FilterChain>,
    differ: &mut DiffGenerator,
    progress: &ProgressBar,
) -> Result<usize> {
    let (source_sender, source_receiver) = sync_channel::<Result<Option<Frame<T>>>>(1);
    let source_producer = std::thread::spawn(move || {
        loop {
            let mut frame = profile::time(profile::MetricId::SourceGetFrame, || {
                source_reader.get_frame::<T>()
            });
            if let Some(f) = filters.as_ref() {
                frame = profile::time(profile::MetricId::SourceFilter, || {
                    frame.map(|opt| opt.map(|source_frame| f.apply(source_frame, source_bd)))
                });
            }
            let should_stop = !matches!(frame, Ok(Some(_)));

            if source_sender.send(frame).is_err() || should_stop {
                break;
            }
        }
    });
    let (denoised_sender, denoised_receiver) = sync_channel::<Result<Option<Frame<U>>>>(1);
    let denoised_producer = std::thread::spawn(move || {
        loop {
            let frame = profile::time(profile::MetricId::DenoisedGetFrame, || {
                denoised_reader.get_frame::<U>()
            });
            let should_stop = !matches!(frame, Ok(Some(_)));

            if denoised_sender.send(frame).is_err() || should_stop {
                break;
            }
        }
    });

    let mut frames = 0usize;
    let mut result = Ok(());
    loop {
        debug!("Diffing next frame");
        let source_msg = profile::time(profile::MetricId::ConsumerRecv, || source_receiver.recv());
        let denoised_msg =
            profile::time(profile::MetricId::ConsumerRecv, || denoised_receiver.recv());
        match (source_msg, denoised_msg) {
            (Ok(Ok(Some(source_frame))), Ok(Ok(Some(denoised_frame)))) => {
                if let Err(e) = profile::time(profile::MetricId::DifferDiffFrame, || {
                    differ.diff_frame(&source_frame, &denoised_frame)
                }) {
                    result = Err(e);
                    break;
                }
                frames += 1;
                progress.inc(1);
            }
            (Ok(Ok(None)), Ok(Ok(None))) => {
                break;
            }
            (Ok(Ok(_)), Ok(Ok(_))) => {
                warn!(
                    "Videos did not have equal frame counts. Resulting grain table may not be as \
                     expected."
                );
                break;
            }
            (Ok(Err(e)), _) | (_, Ok(Err(e))) => {
                result = Err(e);
                break;
            }
            (Err(_), _) | (_, Err(_)) => {
                break;
            }
        }
    }

    drop(source_receiver);
    drop(denoised_receiver);
    source_producer
        .join()
        .map_err(|_| anyhow!("source read-ahead thread panicked"))?;
    denoised_producer
        .join()
        .map_err(|_| anyhow!("denoised read-ahead thread panicked"))?;
    result?;

    Ok(frames)
}

fn diff_frame_pairs_preconverted_u8(
    mut source_reader: BitstreamReader,
    mut denoised_reader: BitstreamReader,
    filters: Option<FilterChain>,
    differ: &mut DiffGenerator,
    progress: &ProgressBar,
) -> Result<usize> {
    let (source_sender, source_receiver) = sync_channel::<Result<Option<Frame<u8>>>>(1);
    let source_producer = std::thread::spawn(move || {
        let filter_bd = NonZeroU8::new(8).expect("non-zero constant");
        loop {
            let mut frame = profile::time(profile::MetricId::SourceGetFrame, || {
                source_reader.get_frame_u8()
            });
            if let Some(f) = filters.as_ref() {
                frame = profile::time(profile::MetricId::SourceFilter, || {
                    frame.map(|opt| opt.map(|source_frame| f.apply(source_frame, filter_bd)))
                });
            }
            let should_stop = !matches!(frame, Ok(Some(_)));

            if source_sender.send(frame).is_err() || should_stop {
                break;
            }
        }
    });
    let (denoised_sender, denoised_receiver) = sync_channel::<Result<Option<Frame<u8>>>>(1);
    let denoised_producer = std::thread::spawn(move || {
        loop {
            let frame = profile::time(profile::MetricId::DenoisedGetFrame, || {
                denoised_reader.get_frame_u8()
            });
            let should_stop = !matches!(frame, Ok(Some(_)));

            if denoised_sender.send(frame).is_err() || should_stop {
                break;
            }
        }
    });

    let mut frames = 0usize;
    let mut result = Ok(());
    loop {
        debug!("Diffing next frame");
        let source_msg = profile::time(profile::MetricId::ConsumerRecv, || source_receiver.recv());
        let denoised_msg =
            profile::time(profile::MetricId::ConsumerRecv, || denoised_receiver.recv());
        match (source_msg, denoised_msg) {
            (Ok(Ok(Some(source_frame))), Ok(Ok(Some(denoised_frame)))) => {
                if let Err(e) = profile::time(profile::MetricId::DifferDiffFrame, || {
                    differ.diff_frame(&source_frame, &denoised_frame)
                }) {
                    result = Err(e);
                    break;
                }
                frames += 1;
                progress.inc(1);
            }
            (Ok(Ok(None)), Ok(Ok(None))) => {
                break;
            }
            (Ok(Ok(_)), Ok(Ok(_))) => {
                warn!(
                    "Videos did not have equal frame counts. Resulting grain table may not be as \
                     expected."
                );
                break;
            }
            (Ok(Err(e)), _) | (_, Ok(Err(e))) => {
                result = Err(e);
                break;
            }
            (Err(_), _) | (_, Err(_)) => {
                break;
            }
        }
    }

    drop(source_receiver);
    drop(denoised_receiver);
    source_producer
        .join()
        .map_err(|_| anyhow!("source read-ahead thread panicked"))?;
    denoised_producer
        .join()
        .map_err(|_| anyhow!("denoised read-ahead thread panicked"))?;
    result?;

    Ok(frames)
}

/// Write one timestamped grain segment in `filmgrn1` table text format.
///
/// Also used by the binary's `inspect` command.
pub fn write_film_grain_segment(
    segment: &GrainTableSegment,
    output: &mut BufWriter<File>,
) -> anyhow::Result<()> {
    let params = &segment.grain_params;

    writeln!(
        output,
        "E {} {} 1 {} 1",
        segment.start_time, segment.end_time, params.grain_seed,
    )?;
    writeln!(
        output,
        "\tp {} {} {} {} {} {} {} {} {} {} {} {}",
        params.ar_coeff_lag,
        params.ar_coeff_shift,
        params.grain_scale_shift,
        params.scaling_shift,
        u8::from(params.chroma_scaling_from_luma),
        u8::from(params.overlap_flag),
        params.cb_mult,
        params.cb_luma_mult,
        params.cb_offset,
        params.cr_mult,
        params.cr_luma_mult,
        params.cr_offset
    )?;

    write!(output, "\tsY {} ", params.scaling_points_y.len())?;
    for point in &params.scaling_points_y {
        write!(output, " {} {}", point[0], point[1])?;
    }
    writeln!(output)?;

    write!(output, "\tsCb {}", params.scaling_points_cb.len())?;
    for point in &params.scaling_points_cb {
        write!(output, " {} {}", point[0], point[1])?;
    }
    writeln!(output)?;

    write!(output, "\tsCr {}", params.scaling_points_cr.len())?;
    for point in &params.scaling_points_cr {
        write!(output, " {} {}", point[0], point[1])?;
    }
    writeln!(output)?;

    write!(output, "\tcY")?;
    for coeff in &params.ar_coeffs_y {
        write!(output, " {}", *coeff)?;
    }
    writeln!(output)?;

    write!(output, "\tcCb")?;
    for coeff in &params.ar_coeffs_cb {
        write!(output, " {}", *coeff)?;
    }
    writeln!(output)?;

    write!(output, "\tcCr")?;
    for coeff in &params.ar_coeffs_cr {
        write!(output, " {}", *coeff)?;
    }
    writeln!(output)?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{GrainTableSegment, Shaping, av1c_with_sequence_header, shape_segments};

    const TABLE: &str = "filmgrn1
E 0 10000000 1 7391 1
	p 3 7 0 10 0 1 128 192 256 128 192 256
	sY 3  0 40 128 40 255 40
	sCb 2 0 20 255 20
	sCr 2 0 20 255 20
	cY 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20 21 22 23 24
	cCb 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20 21 22 23 24 25
	cCr 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20 21 22 23 24 26
";

    fn shaped(shaping: Shaping) -> GrainTableSegment {
        let mut segments: Vec<GrainTableSegment> = av1_grain::parse_grain_table(TABLE)
            .expect("valid table")
            .into_iter()
            .map(Into::into)
            .collect();
        shape_segments(&mut segments, &shaping);
        // The shaped table must still be a valid table.
        // Tests run in parallel, so each call needs its own file.
        static CALLS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let call = CALLS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "grav1synth-shape-{}-{call}.tbl",
            std::process::id()
        ));
        {
            let mut out = std::io::BufWriter::new(std::fs::File::create(&path).expect("create"));
            std::io::Write::write_all(
                &mut out,
                b"filmgrn1
",
            )
            .expect("write");
            super::write_film_grain_segment(&segments[0], &mut out).expect("write");
        }
        let text = std::fs::read_to_string(&path).expect("read");
        std::fs::remove_file(&path).ok();
        av1_grain::parse_grain_table(&text).expect("shaped table parses");
        segments.remove(0)
    }

    #[test]
    fn default_shaping_changes_nothing() {
        let params = shaped(Shaping::default()).grain_params;
        assert_eq!(
            params.scaling_points_y.as_slice(),
            &[[0, 40], [128, 40], [255, 40]]
        );
        assert_eq!(params.ar_coeffs_y.len(), 24);
        assert_eq!(params.scaling_points_cb.len(), 2);
    }

    #[test]
    fn one_plane_chroma_tables_are_rejected() {
        let mut segment = shaped(Shaping::default());
        assert!(super::check_chroma_pairs(std::slice::from_ref(&segment)).is_ok());
        segment.grain_params.scaling_points_cr.clear();
        assert!(super::check_chroma_pairs(std::slice::from_ref(&segment)).is_err());
        let luma_only = shaped(Shaping {
            luma_only: true,
            ..Shaping::default()
        });
        assert!(super::check_chroma_pairs(&[luma_only]).is_ok());
    }

    #[test]
    fn luma_only_drops_colour_points() {
        let params = shaped(Shaping {
            luma_only: true,
            ..Shaping::default()
        })
        .grain_params;
        assert!(params.scaling_points_cb.is_empty());
        assert!(params.scaling_points_cr.is_empty());
        assert_eq!(params.scaling_points_y.len(), 3);
    }

    #[test]
    fn highlight_rolloff_fades_to_a_quarter() {
        let params = shaped(Shaping {
            highlight_rolloff: Some((180, 240)),
            ..Shaping::default()
        })
        .grain_params;
        assert_eq!(
            params.scaling_points_y.as_slice(),
            &[[0, 40], [128, 40], [180, 40], [240, 10], [255, 10]]
        );
    }

    #[test]
    fn no_shaping_drops_the_ar_filter_but_keeps_luma_correlation() {
        let params = shaped(Shaping {
            no_shaping: true,
            ..Shaping::default()
        })
        .grain_params;
        assert_eq!(params.ar_coeff_lag, 0);
        assert!(params.ar_coeffs_y.is_empty());
        assert_eq!(params.ar_coeffs_cb.as_slice(), &[25]);
        assert_eq!(params.ar_coeffs_cr.as_slice(), &[26]);
    }

    // SVT-AV1 sequence headers (fixture av1_cfr8): av1C's copy and the in-band one differ in
    // more than the grain flag (last byte: 0x10 = no grain, 0x30 = film_grain_params_present).
    const AV1C_HEADER: [u8; 4] = [0x81, 0x00, 0x0c, 0x00];
    const AV1C_SEQ: [u8; 13] = [
        0x0a, 0x0b, 0x02, 0x00, 0x00, 0x05, 0x59, 0xbf, 0xc7, 0x00, 0xbe, 0x00, 0x10,
    ];
    const INBAND_SEQ: [u8; 13] = [
        0x0a, 0x0b, 0x02, 0x00, 0x00, 0x05, 0x59, 0xbf, 0xc7, 0x1a, 0xbe, 0x60, 0x10,
    ];
    const INBAND_SEQ_GRAIN: [u8; 13] = [
        0x0a, 0x0b, 0x02, 0x00, 0x00, 0x05, 0x59, 0xbf, 0xc7, 0x1a, 0xbe, 0x60, 0x30,
    ];
    const TD: [u8; 2] = [0x12, 0x00];

    fn av1c() -> Vec<u8> {
        [AV1C_HEADER.as_slice(), &AV1C_SEQ].concat()
    }

    #[test]
    fn av1c_takes_the_rewritten_sequence_header_when_grain_changes() {
        let packet = [TD.as_slice(), &INBAND_SEQ_GRAIN].concat();
        assert_eq!(
            av1c_with_sequence_header(&av1c(), &packet),
            [AV1C_HEADER.as_slice(), &INBAND_SEQ_GRAIN].concat()
        );
    }

    #[test]
    fn av1c_is_kept_when_grain_is_unchanged() {
        let packet = [TD.as_slice(), &INBAND_SEQ].concat();
        assert_eq!(av1c_with_sequence_header(&av1c(), &packet), av1c());
    }

    #[test]
    fn av1c_is_kept_without_a_sequence_header_to_swap() {
        assert_eq!(av1c_with_sequence_header(&av1c(), &TD), av1c());
        assert_eq!(
            av1c_with_sequence_header(&[], &INBAND_SEQ_GRAIN),
            Vec::<u8>::new()
        );
        // An OBU without a size field cannot be delimited.
        assert_eq!(av1c_with_sequence_header(&av1c(), &[0x08, 0xcc]), av1c());
    }
}
