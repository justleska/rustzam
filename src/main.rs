use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use eframe::egui;
use std::collections::{HashMap, VecDeque};
use std::f64::consts::PI;
use std::fs::{self, File};
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, RwLock};
use std::thread;
use std::time::{Duration, Instant};

const NFFT: usize = 4096;
const NOVERLAP: usize = 2048;
const HOP: usize = NFFT - NOVERLAP;
const THRESHOLD_PERCENTILE: f64 = 80.0;
const NEIGHBORHOOD_SIZE: usize = 20;
const FAN_VALUE: usize = 10;
const MIC_SAMPLE_RATE: u32 = 44_100;
const DATABASE_FILE: &str = "rustzam_db.bin";
const SONGS_FOLDER: &str = "songs";
const DB_MAGIC: &[u8; 8] = b"RUSTZAM1";

#[derive(Default)]
struct Database {
    fingerprints: HashMap<[u8; 20], Vec<(u32, f64)>>,
    titles: HashMap<u32, String>,
}

impl Database {
    fn save(&self, path: &Path) -> Result<(), String> {
        let temp_path = path.with_extension("bin.tmp");
        let file = File::create(&temp_path).map_err(|e| format!("Cannot create database: {e}"))?;
        let mut out = BufWriter::new(file);
        out.write_all(DB_MAGIC).map_err(io_error)?;

        let mut titles: Vec<_> = self.titles.iter().collect();
        titles.sort_by_key(|(id, _)| **id);
        write_u32(&mut out, titles.len() as u32)?;
        for (id, title) in titles {
            write_u32(&mut out, *id)?;
            write_string(&mut out, title)?;
        }

        let mut hashes: Vec<_> = self.fingerprints.iter().collect();
        hashes.sort_by(|(a, _), (b, _)| a.cmp(b));
        write_u64(&mut out, hashes.len() as u64)?;
        for (hash, entries) in hashes {
            out.write_all(hash).map_err(io_error)?;
            write_u32(&mut out, entries.len() as u32)?;
            for (song_id, offset) in entries {
                write_u32(&mut out, *song_id)?;
                out.write_all(&offset.to_le_bytes()).map_err(io_error)?;
            }
        }
        out.flush().map_err(io_error)?;
        drop(out);

        if path.exists() {
            fs::remove_file(path).map_err(|e| format!("Cannot replace old database: {e}"))?;
        }
        fs::rename(&temp_path, path).map_err(|e| format!("Cannot finish saving database: {e}"))?;
        Ok(())
    }

    fn load(path: &Path) -> Result<Self, String> {
        let file = File::open(path).map_err(|e| format!("Cannot open database: {e}"))?;
        let mut input = BufReader::new(file);
        let mut magic = [0_u8; 8];
        input.read_exact(&mut magic).map_err(io_error)?;
        if &magic != DB_MAGIC {
            return Err("The database has an unknown format".into());
        }

        let title_count = read_u32(&mut input)? as usize;
        if title_count > 1_000_000 {
            return Err("The database contains an unreasonable number of songs".into());
        }
        let mut db = Self::default();
        for _ in 0..title_count {
            let id = read_u32(&mut input)?;
            let title = read_string(&mut input)?;
            db.titles.insert(id, title);
        }

        let hash_count = read_u64(&mut input)? as usize;
        if hash_count > 100_000_000 {
            return Err("The database contains an unreasonable number of hashes".into());
        }
        for _ in 0..hash_count {
            let mut hash = [0_u8; 20];
            input.read_exact(&mut hash).map_err(io_error)?;
            let count = read_u32(&mut input)? as usize;
            if count > 10_000_000 {
                return Err("A database hash has too many entries".into());
            }
            let mut entries = Vec::with_capacity(count);
            for _ in 0..count {
                let song_id = read_u32(&mut input)?;
                let mut bytes = [0_u8; 8];
                input.read_exact(&mut bytes).map_err(io_error)?;
                entries.push((song_id, f64::from_le_bytes(bytes)));
            }
            db.fingerprints.insert(hash, entries);
        }
        Ok(db)
    }
}

fn io_error(error: std::io::Error) -> String {
    error.to_string()
}

fn write_u32(out: &mut impl Write, value: u32) -> Result<(), String> {
    out.write_all(&value.to_le_bytes()).map_err(io_error)
}
fn write_u64(out: &mut impl Write, value: u64) -> Result<(), String> {
    out.write_all(&value.to_le_bytes()).map_err(io_error)
}
fn write_string(out: &mut impl Write, value: &str) -> Result<(), String> {
    let bytes = value.as_bytes();
    if bytes.len() > u32::MAX as usize {
        return Err("A filename is too long to save".into());
    }
    write_u32(out, bytes.len() as u32)?;
    out.write_all(bytes).map_err(io_error)
}
fn read_u32(input: &mut impl Read) -> Result<u32, String> {
    let mut bytes = [0_u8; 4];
    input.read_exact(&mut bytes).map_err(io_error)?;
    Ok(u32::from_le_bytes(bytes))
}
fn read_u64(input: &mut impl Read) -> Result<u64, String> {
    let mut bytes = [0_u8; 8];
    input.read_exact(&mut bytes).map_err(io_error)?;
    Ok(u64::from_le_bytes(bytes))
}
fn read_string(input: &mut impl Read) -> Result<String, String> {
    let len = read_u32(input)? as usize;
    if len > 16 * 1024 * 1024 {
        return Err("A filename in the database is unreasonably long".into());
    }
    let mut bytes = vec![0_u8; len];
    input.read_exact(&mut bytes).map_err(io_error)?;
    String::from_utf8(bytes).map_err(|e| format!("Invalid filename in database: {e}"))
}

#[derive(Clone, Copy)]
struct WavData {
    sample_rate: u32,
    channels: u16,
    format: u16,
    bits_per_sample: u16,
    block_align: u16,
    data_start: usize,
    data_len: usize,
}

fn read_wav(path: &Path) -> Result<(u32, Vec<f64>), String> {
    let bytes = fs::read(path).map_err(|e| format!("Cannot read {}: {e}", path.display()))?;
    let wav = parse_wav_header(&bytes)?;
    let bytes_per_sample = (wav.bits_per_sample / 8) as usize;
    if bytes_per_sample == 0 || wav.block_align == 0 || wav.channels == 0 {
        return Err("Invalid WAV sample layout".into());
    }
    let data_end = wav.data_start.saturating_add(wav.data_len).min(bytes.len());
    let audio_bytes = &bytes[wav.data_start..data_end];
    let frame_count = audio_bytes.len() / wav.block_align as usize;
    let mut samples = Vec::with_capacity(frame_count);

    for frame in 0..frame_count {
        let offset = frame * wav.block_align as usize;
        let raw = &audio_bytes[offset..offset + bytes_per_sample]; // First channel, as in the Python version.
        let value = match (wav.format, wav.bits_per_sample) {
            (1, 8) => raw[0] as f64, // WAV PCM 8-bit is unsigned; DC is removed in the spectrogram.
            (1, 16) => i16::from_le_bytes([raw[0], raw[1]]) as f64,
            (1, 24) => {
                let packed = (raw[0] as i32) | ((raw[1] as i32) << 8) | ((raw[2] as i32) << 16);
                let signed = if packed & 0x80_0000 != 0 { packed | !0xFF_FFFF } else { packed };
                signed as f64
            }
            (1, 32) => i32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]) as f64,
            (3, 32) => f32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]) as f64,
            (3, 64) => f64::from_le_bytes([
                raw[0], raw[1], raw[2], raw[3], raw[4], raw[5], raw[6], raw[7],
            ]),
            _ => {
                return Err(format!(
                    "Unsupported WAV encoding: format {}, {} bits per sample",
                    wav.format, wav.bits_per_sample
                ));
            }
        };
        samples.push(value);
    }

    if samples.is_empty() {
        return Err("The WAV file contains no audio samples".into());
    }
    Ok((wav.sample_rate, samples))
}

fn parse_wav_header(bytes: &[u8]) -> Result<WavData, String> {
    if bytes.len() < 12 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return Err("This file is not a standard RIFF/WAVE file".into());
    }
    let mut fmt: Option<(u16, u16, u32, u16, u16)> = None;
    let mut data: Option<(usize, usize)> = None;
    let mut cursor = 12_usize;

    while cursor + 8 <= bytes.len() {
        let id = &bytes[cursor..cursor + 4];
        let size = u32::from_le_bytes([
            bytes[cursor + 4], bytes[cursor + 5], bytes[cursor + 6], bytes[cursor + 7],
        ]) as usize;
        let start = cursor + 8;
        let end = start.saturating_add(size);
        if end > bytes.len() {
            return Err("The WAV file has a truncated chunk".into());
        }

        if id == b"fmt " {
            if size < 16 {
                return Err("The WAV format chunk is too short".into());
            }
            let mut encoding = u16::from_le_bytes([bytes[start], bytes[start + 1]]);
            let channels = u16::from_le_bytes([bytes[start + 2], bytes[start + 3]]);
            let sample_rate = u32::from_le_bytes([
                bytes[start + 4], bytes[start + 5], bytes[start + 6], bytes[start + 7],
            ]);
            let block_align = u16::from_le_bytes([bytes[start + 12], bytes[start + 13]]);
            let bits = u16::from_le_bytes([bytes[start + 14], bytes[start + 15]]);
            // WAVE_FORMAT_EXTENSIBLE stores the actual sub-format GUID after the common fields.
            if encoding == 0xFFFE && size >= 40 {
                encoding = u16::from_le_bytes([bytes[start + 24], bytes[start + 25]]);
            }
            fmt = Some((encoding, channels, sample_rate, block_align, bits));
        } else if id == b"data" && data.is_none() {
            data = Some((start, size));
        }

        cursor = end + (size & 1);
    }

    let (format, channels, sample_rate, block_align, bits_per_sample) =
        fmt.ok_or_else(|| "The WAV file has no format chunk".to_string())?;
    let (data_start, data_len) = data.ok_or_else(|| "The WAV file has no data chunk".to_string())?;
    if sample_rate == 0 || channels == 0 {
        return Err("The WAV file has an invalid sample rate or channel count".into());
    }
    Ok(WavData {
        sample_rate,
        channels,
        format,
        bits_per_sample,
        block_align,
        data_start,
        data_len,
    })
}

fn build_database<F>(folder: &Path, mut progress: F) -> Result<Database, String>
where
    F: FnMut(f32, String),
{
    fs::create_dir_all(folder).map_err(|e| format!("Cannot create songs folder: {e}"))?;
    let mut files: Vec<PathBuf> = fs::read_dir(folder)
        .map_err(|e| format!("Cannot scan {}: {e}", folder.display()))?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.is_file()
                && path.extension().and_then(|e| e.to_str()).map(|e| e.eq_ignore_ascii_case("wav")) == Some(true)
        })
        .collect();
    files.sort();

    let mut database = Database::default();
    if files.is_empty() {
        progress(1.0, format!("No WAV files found in '{}'. Add songs and refresh.", folder.display()));
        return Ok(database);
    }

    let total = files.len();
    let mut song_id = 0_u32;
    for (index, path) in files.iter().enumerate() {
        let name = path.file_name().unwrap_or_default().to_string_lossy().to_string();
        progress(
            index as f32 / total as f32,
            format!("Fingerprinting {name} ({}/{total})...", index + 1),
        );
        match read_wav(path) {
            Ok((sample_rate, audio)) => {
                let hashes = fingerprint(&audio, sample_rate);
                for (hash, offset) in &hashes {
                    database.fingerprints.entry(*hash).or_default().push((song_id, *offset));
                }
                database.titles.insert(song_id, name.clone());
                progress(
                    (index + 1) as f32 / total as f32,
                    format!("Fingerprinted {name} ({} hashes)", hashes.len()),
                );
                song_id += 1;
            }
            Err(error) => {
                progress(
                    (index + 1) as f32 / total as f32,
                    format!("Skipped {name}: {error}"),
                );
            }
        }
    }
    Ok(database)
}

fn fingerprint(audio: &[f64], sample_rate: u32) -> Vec<([u8; 20], f64)> {
    if audio.len() < NFFT || sample_rate == 0 {
        return Vec::new();
    }

    let mut window = Vec::with_capacity(NFFT);
    for i in 0..NFFT {
        // SciPy's default Hann window is periodic (DFT-even).
        window.push(0.5 - 0.5 * (2.0 * PI * i as f64 / NFFT as f64).cos());
    }
    let window_power: f64 = window.iter().map(|value| value * value).sum();
    let scale = sample_rate as f64 * window_power;
    let frame_count = (audio.len() - NFFT) / HOP + 1;
    let bins = NFFT / 2 + 1;
    let mut spectrogram = vec![0.0_f64; bins * frame_count];
    let mut real = vec![0.0_f64; NFFT];
    let mut imag = vec![0.0_f64; NFFT];

    for frame in 0..frame_count {
        let start = frame * HOP;
        let segment = &audio[start..start + NFFT];
        let mean = segment.iter().sum::<f64>() / NFFT as f64;
        for i in 0..NFFT {
            real[i] = (segment[i] - mean) * window[i];
            imag[i] = 0.0;
        }
        fft(&mut real, &mut imag);

        for bin in 0..bins {
            let mut power = (real[bin] * real[bin] + imag[bin] * imag[bin]) / scale;
            if bin != 0 && bin != NFFT / 2 {
                power *= 2.0; // One-sided PSD scaling, matching scipy.signal.spectrogram.
            }
            spectrogram[bin * frame_count + frame] = 10.0 * (power + 1.0e-10).log10();
        }
    }

    let threshold = percentile(&spectrogram, THRESHOLD_PERCENTILE);
    let local_max = maximum_filter_reflect(&spectrogram, bins, frame_count, NEIGHBORHOOD_SIZE);
    let mut peaks: Vec<(usize, usize)> = Vec::new(); // (frequency bin, frame index)
    for bin in 0..bins {
        for frame in 0..frame_count {
            let index = bin * frame_count + frame;
            if spectrogram[index] == local_max[index] && spectrogram[index] > threshold {
                peaks.push((bin, frame));
            }
        }
    }
    // np.argwhere is frequency-major; the Python code then sorts by time.
    peaks.sort_by_key(|(bin, frame)| (*frame, *bin));

    let mut fingerprints = Vec::new();
    for i in 0..peaks.len() {
        let (bin1, frame1) = peaks[i];
        let time1 = (frame1 * HOP + NFFT / 2) as f64 / sample_rate as f64;
        let freq1 = (bin1 as f64 * sample_rate as f64 / NFFT as f64) as u32;
        for j in 1..FAN_VALUE {
            if i + j >= peaks.len() {
                break;
            }
            let (bin2, frame2) = peaks[i + j];
            let time2 = (frame2 * HOP + NFFT / 2) as f64 / sample_rate as f64;
            let freq2 = (bin2 as f64 * sample_rate as f64 / NFFT as f64) as u32;
            let delta = (time2 - time1).round() as i32;
            if (0..=10).contains(&delta) {
                let key = format!("{freq1}|{freq2}|{delta}");
                fingerprints.push((sha1(key.as_bytes()), time1));
            }
        }
    }
    fingerprints
}

fn fft(real: &mut [f64], imag: &mut [f64]) {
    let n = real.len();
    if n <= 1 || !n.is_power_of_two() || imag.len() != n {
        return;
    }
    let mut j = 0_usize;
    for i in 1..n {
        let mut bit = n >> 1;
        while j & bit != 0 {
            j ^= bit;
            bit >>= 1;
        }
        j ^= bit;
        if i < j {
            real.swap(i, j);
            imag.swap(i, j);
        }
    }

    let mut size = 2;
    while size <= n {
        let half = size / 2;
        let angle = -2.0 * PI / size as f64;
        for offset in 0..half {
            let wr = (angle * offset as f64).cos();
            let wi = (angle * offset as f64).sin();
            let mut start = 0;
            while start < n {
                let even = start + offset;
                let odd = even + half;
                let tr = wr * real[odd] - wi * imag[odd];
                let ti = wr * imag[odd] + wi * real[odd];
                real[odd] = real[even] - tr;
                imag[odd] = imag[even] - ti;
                real[even] += tr;
                imag[even] += ti;
                start += size;
            }
        }
        size <<= 1;
    }
}

fn percentile(values: &[f64], percentile: f64) -> f64 {
    if values.is_empty() {
        return f64::INFINITY;
    }
    let rank = (values.len() - 1) as f64 * (percentile / 100.0);
    let lower = rank.floor() as usize;
    let upper = rank.ceil() as usize;
    let mut ordered = values.to_vec();
    let upper_value = *ordered.select_nth_unstable_by(upper, |a, b| a.total_cmp(b)).1;
    if lower == upper {
        upper_value
    } else {
        let lower_value = *ordered[..upper]
            .select_nth_unstable_by(lower, |a, b| a.total_cmp(b))
            .1;
        lower_value + (upper_value - lower_value) * (rank - lower as f64)
    }
}

fn maximum_filter_reflect(input: &[f64], rows: usize, cols: usize, size: usize) -> Vec<f64> {
    let mut horizontal = vec![0.0_f64; input.len()];
    let mut output = vec![0.0_f64; input.len()];

    for row in 0..rows {
        let line = &input[row * cols..(row + 1) * cols];
        let filtered = sliding_max_reflect(line, size);
        horizontal[row * cols..(row + 1) * cols].copy_from_slice(&filtered);
    }

    let mut column = vec![0.0_f64; rows];
    for col in 0..cols {
        for row in 0..rows {
            column[row] = horizontal[row * cols + col];
        }
        let filtered = sliding_max_reflect(&column, size);
        for row in 0..rows {
            output[row * cols + col] = filtered[row];
        }
    }
    output
}

fn sliding_max_reflect(line: &[f64], width: usize) -> Vec<f64> {
    if line.is_empty() {
        return Vec::new();
    }
    let left = width / 2;
    let right = width - left - 1;
    let extended_len = line.len() + left + right;
    let mut deque: VecDeque<usize> = VecDeque::new();
    let mut output = vec![f64::NEG_INFINITY; line.len()];

    for index in 0..extended_len {
        let source = reflect_index(index as isize - left as isize, line.len());
        let value = line[source];
        while let Some(&back) = deque.back() {
            let back_source = reflect_index(back as isize - left as isize, line.len());
            if line[back_source] <= value {
                deque.pop_back();
            } else {
                break;
            }
        }
        deque.push_back(index);
        while let Some(&front) = deque.front() {
            if front + width <= index {
                deque.pop_front();
            } else {
                break;
            }
        }
        if index + 1 >= width {
            let out_index = index + 1 - width;
            if out_index < output.len() {
                let max_index = *deque.front().unwrap_or(&index);
                let max_source = reflect_index(max_index as isize - left as isize, line.len());
                output[out_index] = line[max_source];
            }
        }
    }
    output
}

fn reflect_index(mut index: isize, len: usize) -> usize {
    if len <= 1 {
        return 0;
    }
    let n = len as isize;
    while index < 0 || index >= n {
        if index < 0 {
            index = -index - 1;
        }
        if index >= n {
            index = 2 * n - index - 1;
        }
    }
    index as usize
}

fn sha1(input: &[u8]) -> [u8; 20] {
    let mut message = input.to_vec();
    let bit_len = (message.len() as u64).wrapping_mul(8);
    message.push(0x80);
    while message.len() % 64 != 56 {
        message.push(0);
    }
    message.extend_from_slice(&bit_len.to_be_bytes());

    let mut h0 = 0x67452301_u32;
    let mut h1 = 0xEFCDAB89_u32;
    let mut h2 = 0x98BADCFE_u32;
    let mut h3 = 0x10325476_u32;
    let mut h4 = 0xC3D2E1F0_u32;

    for chunk in message.chunks_exact(64) {
        let mut w = [0_u32; 80];
        for i in 0..16 {
            let p = i * 4;
            w[i] = u32::from_be_bytes([chunk[p], chunk[p + 1], chunk[p + 2], chunk[p + 3]]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }

        let (mut a, mut b, mut c, mut d, mut e) = (h0, h1, h2, h3, h4);
        for (i, word) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A827999),
                20..=39 => (b ^ c ^ d, 0x6ED9EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1BBCDC),
                _ => (b ^ c ^ d, 0xCA62C1D6),
            };
            let temp = a.rotate_left(5).wrapping_add(f).wrapping_add(e).wrapping_add(k).wrapping_add(*word);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h0 = h0.wrapping_add(a);
        h1 = h1.wrapping_add(b);
        h2 = h2.wrapping_add(c);
        h3 = h3.wrapping_add(d);
        h4 = h4.wrapping_add(e);
    }

    let mut output = [0_u8; 20];
    output[0..4].copy_from_slice(&h0.to_be_bytes());
    output[4..8].copy_from_slice(&h1.to_be_bytes());
    output[8..12].copy_from_slice(&h2.to_be_bytes());
    output[12..16].copy_from_slice(&h3.to_be_bytes());
    output[16..20].copy_from_slice(&h4.to_be_bytes());
    output
}

fn match_fingerprint(
    query_hashes: &[([u8; 20], f64)],
    database: &Database,
) -> (Option<u32>, u32) {
    let mut matches: HashMap<u32, HashMap<i64, u32>> = HashMap::new();
    for (hash, query_time) in query_hashes {
        if let Some(entries) = database.fingerprints.get(hash) {
            for (song_id, song_time) in entries {
                let difference = (song_time - query_time).round() as i64;
                *matches.entry(*song_id).or_default().entry(difference).or_default() += 1;
            }
        }
    }

    let mut best_song = None;
    let mut best_count = 0_u32;
    for (song_id, offsets) in matches {
        let count = offsets.values().copied().max().unwrap_or(0);
        if count > best_count {
            best_count = count;
            best_song = Some(song_id);
        }
    }
    (best_song, best_count)
}

fn confidence(score: u32) -> &'static str {
    if score >= 20 {
        "High confidence"
    } else if score >= 10 {
        "Moderate confidence"
    } else {
        "Low confidence"
    }
}

fn resample_linear(input: &[f64], from_rate: u32, to_rate: u32) -> Vec<f64> {
    if input.is_empty() || from_rate == 0 || to_rate == 0 || from_rate == to_rate {
        return input.to_vec();
    }
    let output_len = ((input.len() as u128 * to_rate as u128) / from_rate as u128) as usize;
    let mut output = Vec::with_capacity(output_len);
    let ratio = from_rate as f64 / to_rate as f64;
    for index in 0..output_len {
        let position = index as f64 * ratio;
        let left = position.floor() as usize;
        let right = (left + 1).min(input.len() - 1);
        let fraction = position - left as f64;
        output.push(input[left.min(input.len() - 1)] * (1.0 - fraction) + input[right] * fraction);
    }
    output
}

fn build_audio_stream_f32(
    device: &cpal::Device,
    config: &cpal::StreamConfig,
    channels: usize,
    sender: Sender<Vec<f64>>,
) -> Result<cpal::Stream, String> {
    device
        .build_input_stream(
            config,
            move |data: &[f32], _| {
                let mut mono_samples = Vec::with_capacity(data.len() / channels.max(1));
                for frame in data.chunks(channels.max(1)) {
                    if !frame.is_empty() {
                        let mono = frame.iter().map(|v| *v as f64).sum::<f64>() / frame.len() as f64;
                        mono_samples.push(mono * 32767.0);
                    }
                }
                if !mono_samples.is_empty() { let _ = sender.send(mono_samples); }
            },
            |error| eprintln!("Microphone stream error: {error}"),
            None,
        )
        .map_err(|e| format!("Cannot start microphone input: {e}"))
}

fn build_audio_stream_i16(
    device: &cpal::Device,
    config: &cpal::StreamConfig,
    channels: usize,
    sender: Sender<Vec<f64>>,
) -> Result<cpal::Stream, String> {
    device
        .build_input_stream(
            config,
            move |data: &[i16], _| {
                let mut mono_samples = Vec::with_capacity(data.len() / channels.max(1));
                for frame in data.chunks(channels.max(1)) {
                    if !frame.is_empty() {
                        let mono = frame.iter().map(|v| *v as f64).sum::<f64>() / frame.len() as f64;
                        mono_samples.push(mono);
                    }
                }
                if !mono_samples.is_empty() { let _ = sender.send(mono_samples); }
            },
            |error| eprintln!("Microphone stream error: {error}"),
            None,
        )
        .map_err(|e| format!("Cannot start microphone input: {e}"))
}

fn build_audio_stream_u16(
    device: &cpal::Device,
    config: &cpal::StreamConfig,
    channels: usize,
    sender: Sender<Vec<f64>>,
) -> Result<cpal::Stream, String> {
    device
        .build_input_stream(
            config,
            move |data: &[u16], _| {
                let mut mono_samples = Vec::with_capacity(data.len() / channels.max(1));
                for frame in data.chunks(channels.max(1)) {
                    if !frame.is_empty() {
                        let mono = frame.iter().map(|v| *v as f64 - 32768.0).sum::<f64>() / frame.len() as f64;
                        mono_samples.push(mono);
                    }
                }
                if !mono_samples.is_empty() { let _ = sender.send(mono_samples); }
            },
            |error| eprintln!("Microphone stream error: {error}"),
            None,
        )
        .map_err(|e| format!("Cannot start microphone input: {e}"))
}

fn record_audio(duration: u32, sender: &Sender<UiEvent>) -> Result<(u32, Vec<f64>), String> {
    let host = cpal::default_host();
    let device = host.default_input_device().ok_or_else(|| "No microphone input device was found".to_string())?;
    let supported = device.default_input_config().map_err(|e| format!("Cannot read microphone configuration: {e}"))?;
    let source_rate = supported.sample_rate().0;
    let channels = supported.channels() as usize;
    let config: cpal::StreamConfig = supported.clone().into();
    let (sample_sender, sample_receiver) = mpsc::channel::<Vec<f64>>();

    let stream = match supported.sample_format() {
        cpal::SampleFormat::F32 => build_audio_stream_f32(&device, &config, channels, sample_sender)?,
        cpal::SampleFormat::I16 => build_audio_stream_i16(&device, &config, channels, sample_sender)?,
        cpal::SampleFormat::U16 => build_audio_stream_u16(&device, &config, channels, sample_sender)?,
        format => return Err(format!("Unsupported microphone sample format: {format:?}")),
    };
    stream.play().map_err(|e| format!("Cannot begin recording: {e}"))?;

    let start = Instant::now();
    let total_duration = Duration::from_secs(duration as u64);
    let mut audio = Vec::with_capacity(source_rate as usize * duration as usize);
    let mut last_visual = Instant::now();
    let mut last_status = Instant::now();
    let mut visual_start = 0_usize;
    while start.elapsed() < total_duration {
        match sample_receiver.recv_timeout(Duration::from_millis(100)) {
            Ok(samples) => audio.extend(samples),
            Err(mpsc::RecvTimeoutError::Timeout) => {},
            Err(mpsc::RecvTimeoutError::Disconnected) => return Err("Microphone input stopped unexpectedly".into()),
        }
        let elapsed = start.elapsed().as_secs_f32();
        if last_status.elapsed() >= Duration::from_millis(100) {
            let progress = (elapsed / duration.max(1) as f32).min(1.0) * 35.0;
            let _ = sender.send(UiEvent::Status(
                progress,
                format!("Recording audio from microphone... {:.1}/{duration}s", elapsed.min(duration as f32)),
            ));
            last_status = Instant::now();
        }
        if last_visual.elapsed() >= Duration::from_millis(120) && audio.len() > visual_start {
            let chunk_start = audio.len().saturating_sub(4096);
            let chunk = audio[chunk_start..].to_vec();
            let _ = sender.send(UiEvent::Visual(chunk));
            visual_start = audio.len();
            last_visual = Instant::now();
        }
    }
    drop(stream);
    if audio.is_empty() {
        return Err("The microphone did not deliver any samples".into());
    }
    let audio = resample_linear(&audio, source_rate, MIC_SAMPLE_RATE);
    Ok((MIC_SAMPLE_RATE, audio))
}

#[derive(Clone)]
enum UiEvent {
    Status(f32, String),
    Visual(Vec<f64>),
    DatabaseReady(String),
    Result(String, String),
    Error(String),
}

#[derive(PartialEq, Eq, Clone, Copy)]
enum Screen {
    Home,
    Duration,
    Working,
    Result,
}

struct RustzamApp {
    database: Arc<RwLock<Database>>,
    sender: Sender<UiEvent>,
    receiver: Receiver<UiEvent>,
    screen: Screen,
    duration: u32,
    progress: f32,
    status: String,
    database_ready: bool,
    working: bool,
    result_title: String,
    result_details: String,
    waveform: Vec<f64>,
    spectrum: Vec<f64>,
    volume_db: f64,
    sample_rate: u32,
    last_error: Option<String>,
}

impl RustzamApp {
    fn new(cc: &eframe::CreationContext<'_>) -> Self {
        cc.egui_ctx.set_visuals(egui::Visuals::light());
        let (sender, receiver) = mpsc::channel();
        let database = Arc::new(RwLock::new(Database::default()));
        let db_for_thread = Arc::clone(&database);
        let initial_sender = sender.clone();
        thread::spawn(move || {
            let path = Path::new(DATABASE_FILE);
            let (result, needs_save) = if path.exists() {
                match Database::load(path) {
                    Ok(db) => (Ok(db), false),
                    Err(load_error) => {
                        let _ = initial_sender.send(UiEvent::Status(0.0, format!("Saved database could not be loaded ({load_error}); rebuilding...")));
                        (build_database(Path::new(SONGS_FOLDER), |p, text| {
                            let _ = initial_sender.send(UiEvent::Status(p * 90.0, text));
                        }), true)
                    }
                }
            } else {
                (build_database(Path::new(SONGS_FOLDER), |p, text| {
                    let _ = initial_sender.send(UiEvent::Status(p * 90.0, text));
                }), true)
            };
            match result {
                Ok(db) => {
                    let count = db.titles.len();
                    if let Ok(mut lock) = db_for_thread.write() {
                        *lock = db;
                        if needs_save {
                            if let Err(error) = lock.save(path) {
                                let _ = initial_sender.send(UiEvent::Status(95.0, format!("Database built, but could not save it: {error}")));
                            }
                        }
                    }
                    let _ = initial_sender.send(UiEvent::DatabaseReady(format!("Database ready — {count} song(s) loaded")));
                }
                Err(error) => { let _ = initial_sender.send(UiEvent::Error(error)); }
            }
        });

        Self {
            database,
            sender,
            receiver,
            screen: Screen::Home,
            duration: 10,
            progress: 0.0,
            status: "Loading music database...".into(),
            database_ready: false,
            working: false,
            result_title: "Ready to Identify Music".into(),
            result_details: "Welcome to Rustzam!\n\nTo identify music:\n1. Choose 'Listen with Mic' to record from your microphone.\n2. Choose 'Select WAV File' to identify an existing recording.\n\nPut your reference WAV files in the 'songs' folder, then refresh the database.".into(),
            waveform: Vec::new(),
            spectrum: Vec::new(),
            volume_db: -100.0,
            sample_rate: MIC_SAMPLE_RATE,
            last_error: None,
        }
    }

    fn listen_with_mic(&mut self) {
        if !self.database_ready || self.working { return; }
        self.screen = Screen::Duration;
        self.last_error = None;
        self.result_title = "Select Recording Duration".into();
        self.result_details = "Choose how many seconds to listen, then start recording.".into();
    }

    fn start_recording(&mut self) {
        self.screen = Screen::Working;
        self.working = true;
        self.progress = 0.0;
        self.status = "Opening microphone...".into();
        self.waveform.clear();
        self.spectrum.clear();
        let duration = self.duration;
        let sender = self.sender.clone();
        let database = Arc::clone(&self.database);
        thread::spawn(move || {
            let _ = sender.send(UiEvent::Status(2.0, "Recording audio from microphone...".into()));
            let (sample_rate, audio) = match record_audio(duration, &sender) {
                Ok(value) => value,
                Err(error) => { let _ = sender.send(UiEvent::Error(error)); return; }
            };
            process_audio(audio, sample_rate, &database, &sender);
        });
    }

    fn choose_file(&mut self) {
        if !self.database_ready || self.working { return; }
        let file = rfd::FileDialog::new()
            .add_filter("WAV audio", &["wav", "wave"])
            .set_title("Choose an audio file")
            .pick_file();
        if let Some(path) = file {
            self.process_file(path);
        }
    }

    fn process_file(&mut self, path: PathBuf) {
        self.screen = Screen::Working;
        self.working = true;
        self.progress = 0.0;
        self.status = format!("Reading {}...", path.file_name().unwrap_or_default().to_string_lossy());
        self.last_error = None;
        let database = Arc::clone(&self.database);
        let sender = self.sender.clone();
        thread::spawn(move || {
            let name = path.file_name().unwrap_or_default().to_string_lossy().to_string();
            let _ = sender.send(UiEvent::Status(15.0, format!("Reading file: {name}")));
            let (sample_rate, audio) = match read_wav(&path) {
                Ok(audio) => audio,
                Err(error) => { let _ = sender.send(UiEvent::Error(error)); return; }
            };
            process_audio(audio, sample_rate, &database, &sender);
        });
    }

    fn refresh_database(&mut self) {
        if self.working { return; }
        self.working = true;
        self.screen = Screen::Working;
        self.progress = 0.0;
        self.status = "Refreshing song database...".into();
        self.last_error = None;
        let database = Arc::clone(&self.database);
        let sender = self.sender.clone();
        thread::spawn(move || {
            let result = build_database(Path::new(SONGS_FOLDER), |progress, status| {
                let _ = sender.send(UiEvent::Status(progress * 85.0, status));
            });
            match result {
                Ok(new_database) => {
                    let count = new_database.titles.len();
                    if let Ok(mut lock) = database.write() {
                        *lock = new_database;
                        if let Err(error) = lock.save(Path::new(DATABASE_FILE)) {
                            let _ = sender.send(UiEvent::Error(error));
                            return;
                        }
                    } else {
                        let _ = sender.send(UiEvent::Error("The database lock was poisoned".into()));
                        return;
                    }
                    let _ = sender.send(UiEvent::DatabaseReady(format!("Database refresh complete — {count} song(s) loaded")));
                }
                Err(error) => { let _ = sender.send(UiEvent::Error(error)); }
            }
        });
    }

    fn handle_events(&mut self) {
        while let Ok(event) = self.receiver.try_recv() {
            match event {
                UiEvent::Status(progress, status) => {
                    self.progress = progress.clamp(0.0, 100.0);
                    self.status = status;
                }
                UiEvent::Visual(samples) => self.update_visuals(samples),
                UiEvent::DatabaseReady(status) => {
                    self.database_ready = true;
                    self.working = false;
                    self.progress = 100.0;
                    self.status = status;
                    if self.screen == Screen::Working { self.screen = Screen::Home; }
                }
                UiEvent::Result(title, details) => {
                    self.working = false;
                    self.progress = 100.0;
                    self.status = "Match complete".into();
                    self.result_title = title;
                    self.result_details = details;
                    self.screen = Screen::Result;
                }
                UiEvent::Error(error) => {
                    self.working = false;
                    self.last_error = Some(error.clone());
                    self.result_title = "Something went wrong".into();
                    self.result_details = error;
                    self.screen = Screen::Result;
                }
            }
        }
    }

    fn update_visuals(&mut self, samples: Vec<f64>) {
        if samples.is_empty() { return; }
        let peak = samples.iter().fold(0.0_f64, |m, v| m.max(v.abs()));
        let divisor = peak.max(1.0);
        self.waveform = samples.iter().step_by((samples.len() / 700).max(1)).map(|v| v / divisor).collect();
        let rms = (samples.iter().map(|v| v * v).sum::<f64>() / samples.len() as f64).sqrt();
        self.volume_db = if rms > 0.0 { 20.0 * rms.log10() } else { -100.0 };
        self.spectrum = make_spectrum(&samples);
    }
}

fn process_audio(audio: Vec<f64>, sample_rate: u32, database: &Arc<RwLock<Database>>, sender: &Sender<UiEvent>) {
    let _ = sender.send(UiEvent::Status(45.0, "Processing audio fingerprint...".into()));
    let query_hashes = fingerprint(&audio, sample_rate);
    let _ = sender.send(UiEvent::Status(
        75.0,
        format!("Extracted {} fingerprint hashes. Matching...", query_hashes.len()),
    ));

    let (best_song, score, title) = {
        let db = match database.read() {
            Ok(db) => db,
            Err(_) => { let _ = sender.send(UiEvent::Error("The database lock was poisoned".into())); return; }
        };
        let (song, score) = match_fingerprint(&query_hashes, &db);
        let title = song.and_then(|id| db.titles.get(&id).cloned());
        (song, score, title)
    };

    let mut details = String::new();
    let title_text = if let (Some(_), Some(song_title)) = (best_song, title) {
        details.push_str(&format!("Match Score: {score}\nConfidence: {}\n", confidence(score)));
        format!("Identified Song: {song_title}")
    } else {
        details.push_str("Sorry, we couldn't identify this song.\nTry again with a clearer audio sample.\n");
        "No Match Found".into()
    };
    details.push_str("\n--- Technical Info ---\n");
    details.push_str(&format!("Sample Rate: {sample_rate} Hz\n"));
    details.push_str(&format!("Total Samples: {}\n", audio.len()));
    details.push_str(&format!("NFFT: {NFFT}\n"));
    details.push_str(&format!("noverlap: {NOVERLAP}\n"));
    details.push_str(&format!("Threshold Percentile: {THRESHOLD_PERCENTILE:.0}\n"));
    details.push_str(&format!("Neighborhood Size: ({NEIGHBORHOOD_SIZE}, {NEIGHBORHOOD_SIZE})\n"));
    details.push_str(&format!("Fan Value: {FAN_VALUE}\n"));
    details.push_str(&format!("Number of fingerprint hashes extracted: {}\n", query_hashes.len()));
    if query_hashes.is_empty() {
        details.push_str("\nNote: the audio is shorter than one 4096-sample analysis window, so no hashes were generated.\n");
    }
    let _ = sender.send(UiEvent::Status(100.0, "Match complete!".into()));
    let _ = sender.send(UiEvent::Result(title_text, details));
}

fn make_spectrum(samples: &[f64]) -> Vec<f64> {
    if samples.is_empty() { return Vec::new(); }
    let n = NFFT;
    let mut real = vec![0.0; n];
    let mut imag = vec![0.0; n];
    let count = samples.len().min(n);
    let mean = samples[..count].iter().sum::<f64>() / count as f64;
    let peak = samples[..count].iter().fold(0.0_f64, |m, v| m.max(v.abs())).max(1.0);
    for i in 0..count {
        let win = 0.5 - 0.5 * (2.0 * PI * i as f64 / n as f64).cos();
        real[i] = (samples[i] - mean) / peak * win;
    }
    fft(&mut real, &mut imag);
    let mut magnitude: Vec<f64> = (0..=n / 2)
        .map(|i| (real[i] * real[i] + imag[i] * imag[i]).sqrt())
        .collect();
    let max_value = magnitude.iter().copied().fold(0.0_f64, f64::max).max(1.0e-12);
    for value in &mut magnitude { *value /= max_value; }
    magnitude
}

impl eframe::App for RustzamApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.handle_events();
        ctx.request_repaint_after(Duration::from_millis(80));

        egui::TopBottomPanel::top("header")
            .frame(egui::Frame::default().fill(egui::Color32::from_rgb(52, 152, 219)))
            .show(ctx, |ui| {
            ui.add_space(9.0);
            ui.horizontal(|ui| {
                ui.add_space(10.0);
                ui.label(egui::RichText::new("♫").size(34.0).color(egui::Color32::WHITE));
                ui.vertical(|ui| {
                    ui.label(egui::RichText::new("Rustzam").size(27.0).strong().color(egui::Color32::WHITE));
                    ui.label(egui::RichText::new("Music Recognition").size(13.0).color(egui::Color32::WHITE));
                });
            });
            ui.add_space(9.0);
        });

        egui::CentralPanel::default().show(ctx, |ui| {
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                ui.heading(match self.screen {
                    Screen::Home => "Identify music",
                    Screen::Duration => "Microphone recording",
                    Screen::Working => "Working",
                    Screen::Result => "Recognition result",
                });
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let ready = if self.database_ready { "Database ready" } else { "Loading database" };
                    let color = if self.database_ready { egui::Color32::from_rgb(35, 145, 85) } else { egui::Color32::DARK_GRAY };
                    ui.label(egui::RichText::new(ready).color(color).small());
                });
            });
            ui.separator();

            match self.screen {
                Screen::Home => self.show_home(ui),
                Screen::Duration => self.show_duration(ui),
                Screen::Working => self.show_working(ui),
                Screen::Result => self.show_result(ui),
            }

            ui.with_layout(egui::Layout::bottom_up(egui::Align::Min), |ui| {
                ui.separator();
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new("Rustzam Music Recognition").small().color(egui::Color32::GRAY));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(egui::RichText::new(self.status.as_str()).small().color(egui::Color32::DARK_GRAY));
                    });
                });
            });
        });
    }
}

impl RustzamApp {
    fn show_home(&mut self, ui: &mut egui::Ui) {
        ui.add_space(18.0);
        ui.label("Identify a song from your microphone or a WAV recording.");
        ui.add_space(24.0);
        ui.horizontal_wrapped(|ui| {
            let button_size = egui::vec2(210.0, 58.0);
            let enabled = self.database_ready && !self.working;
            if ui.add_enabled(enabled, egui::Button::new(egui::RichText::new("🎤  Listen with Mic").size(16.0).color(egui::Color32::WHITE)).fill(egui::Color32::from_rgb(52, 152, 219)).min_size(button_size)).clicked() {
                self.listen_with_mic();
            }
            if ui.add_enabled(enabled, egui::Button::new(egui::RichText::new("📂  Select WAV File").size(16.0).color(egui::Color32::WHITE)).fill(egui::Color32::from_rgb(46, 204, 113)).min_size(button_size)).clicked() {
                self.choose_file();
            }
        });
        ui.add_space(12.0);
        if ui.add_enabled(!self.working, egui::Button::new("↻  Refresh Database").min_size(egui::vec2(180.0, 34.0))).clicked() {
            self.refresh_database();
        }
        ui.add_space(22.0);
        ui.group(|ui| {
            ui.heading(self.result_title.as_str());
            ui.add_space(8.0);
            egui::ScrollArea::vertical().max_height(280.0).show(ui, |ui| {
                ui.label(self.result_details.as_str());
            });
        });
        ui.add_space(14.0);
        ui.group(|ui| {
            ui.heading("Song library");
            ui.label("Place reference .wav files in the 'songs' folder next to the executable.");
            ui.label("Click 'Refresh Database' after adding or removing files.");
            if let Ok(db) = self.database.read() {
                ui.label(format!("{} song(s) · {} unique fingerprints", db.titles.len(), db.fingerprints.len()));
            }
        });
    }

    fn show_duration(&mut self, ui: &mut egui::Ui) {
        ui.add_space(20.0);
        ui.group(|ui| {
            ui.heading("Recording duration");
            ui.add_space(8.0);
            ui.label("How long should Rustzam listen?");
            ui.add(egui::Slider::new(&mut self.duration, 1..=60).suffix(" seconds"));
            ui.add_space(12.0);
            ui.horizontal(|ui| {
                if ui.button("Start Recording").clicked() { self.start_recording(); }
                if ui.button("Cancel").clicked() { self.screen = Screen::Home; }
            });
        });
    }

    fn show_working(&mut self, ui: &mut egui::Ui) {
        ui.add_space(12.0);
        ui.label(self.status.as_str());
        ui.add(egui::ProgressBar::new(self.progress / 100.0).show_percentage().animate(self.progress < 100.0));
        if !self.waveform.is_empty() {
            ui.add_space(12.0);
            ui.heading("Live audio visualizer");
            draw_waveform(ui, &self.waveform, 125.0);
            ui.horizontal(|ui| {
                ui.label(format!("Volume: {:.1} dB", self.volume_db));
                ui.add(egui::ProgressBar::new((((self.volume_db + 60.0) / 60.0).clamp(0.0, 1.0)) as f32).desired_width(260.0));
            });
            ui.add_space(8.0);
            draw_spectrum(ui, &self.spectrum, 125.0);
        }
        ui.add_space(14.0);
        ui.spinner();
    }

    fn show_result(&mut self, ui: &mut egui::Ui) {
        ui.add_space(16.0);
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new("♫").size(44.0).color(egui::Color32::from_rgb(52, 152, 219)));
            ui.vertical(|ui| {
                ui.heading(self.result_title.as_str());
                ui.label("Music recognition");
            });
        });
        ui.add_space(12.0);
        egui::Frame::group(ui.style()).show(ui, |ui| {
            egui::ScrollArea::vertical().max_height(400.0).show(ui, |ui| {
                ui.label(egui::RichText::new(&self.result_details).monospace().size(13.0));
            });
        });
        ui.add_space(14.0);
        if ui.button("← Back to Rustzam").clicked() {
            self.screen = Screen::Home;
        }
    }
}

fn draw_waveform(ui: &mut egui::Ui, samples: &[f64], height: f32) {
    let width = ui.available_width().max(100.0);
    let (response, painter) = ui.allocate_painter(egui::vec2(width, height), egui::Sense::hover());
    painter.rect_filled(response.rect, 3.0, egui::Color32::from_rgb(12, 16, 20));
    if samples.len() < 2 { return; }
    let mid = response.rect.center().y;
    let scale = height * 0.46;
    let points: Vec<egui::Pos2> = samples.iter().enumerate().map(|(i, value)| {
        let x = response.rect.left() + i as f32 / (samples.len() - 1) as f32 * width;
        egui::pos2(x, mid - (*value as f32).clamp(-1.0, 1.0) * scale)
    }).collect();
    painter.add(egui::Shape::line(points, egui::Stroke::new(1.3_f32, egui::Color32::from_rgb(80, 230, 120))));
}

fn draw_spectrum(ui: &mut egui::Ui, spectrum: &[f64], height: f32) {
    let width = ui.available_width().max(100.0);
    let (response, painter) = ui.allocate_painter(egui::vec2(width, height), egui::Sense::hover());
    painter.rect_filled(response.rect, 3.0, egui::Color32::from_rgb(12, 16, 20));
    if spectrum.is_empty() { return; }
    let count = spectrum.len().min(width as usize);
    let step = (spectrum.len() / count.max(1)).max(1);
    for (index, value) in spectrum.iter().step_by(step).take(count).enumerate() {
        let x = response.rect.left() + index as f32 / count.max(1) as f32 * width;
        let bar_height = (*value as f32).clamp(0.0, 1.0) * (height - 4.0);
        painter.line_segment(
            [egui::pos2(x, response.rect.bottom() - 2.0), egui::pos2(x, response.rect.bottom() - 2.0 - bar_height)],
            egui::Stroke::new(1.2_f32, egui::Color32::from_rgb(70, 210, 230)),
        );
    }
}

fn main() -> eframe::Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([740.0, 790.0])
            .with_min_inner_size([600.0, 600.0]),
        ..Default::default()
    };
    eframe::run_native(
        "Rustzam — Music Recognition",
        options,
        Box::new(|cc| Ok(Box::new(RustzamApp::new(cc)))),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha1_matches_known_digest() {
        let digest = sha1(b"abc");
        let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(hex, "a9993e364706816aba3e25717850c26c9cd0d89d");
    }

    #[test]
    fn fft_finds_bin_centered_sine() {
        let n = 1024;
        let mut real: Vec<f64> = (0..n).map(|i| (2.0 * PI * 32.0 * i as f64 / n as f64).sin()).collect();
        let mut imag = vec![0.0; n];
        fft(&mut real, &mut imag);
        let peak = (0..n / 2).max_by(|a, b| {
            (real[*a] * real[*a] + imag[*a] * imag[*a]).total_cmp(&(real[*b] * real[*b] + imag[*b] * imag[*b]))
        }).unwrap();
        assert_eq!(peak, 32);
    }

    #[test]
    fn reflected_filter_handles_edges() {
        let result = sliding_max_reflect(&[1.0, 2.0, 3.0], 2);
        assert_eq!(result, vec![1.0, 2.0, 3.0]);
    }
}
