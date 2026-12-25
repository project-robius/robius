//! Reads the length and size from the headers of MP4, MOV, WebM, and Matroska (MKV) files.
//!
//! This is for files that the platform can't open, e.g., because it has no codec for them,
//! and for the length of fragmented MP4 files, which most platforms get wrong.

use std::{
    fs::File,
    io::{Read, Result, Seek, SeekFrom},
    path::Path,
    time::{Duration, Instant},
};

use crate::{turned, Metadata, Orientation};

/// Headers are far smaller than this, even those of a video that's many hours long.
const MAX_HEADERS_LEN: u64 = 16 << 20;

/// A long recording can have thousands of fragments, and it takes too long to find them all on a slow disk.
const MAX_FRAGMENTS_TIME: Duration = Duration::from_secs(3);

/// Returns what a file's headers say about it and its pictures, which is nothing if it has another format.
pub(crate) fn read(path: &Path) -> Result<(Metadata, Orientation)> {
    let mut file = File::open(path)?;
    let mut start = [0; 4];
    file.read_exact(&mut start)?;
    let parsed = if number(&start) == EBML {
        let mut headers = Vec::new();
        file.rewind()?;
        file.take(MAX_HEADERS_LEN).read_to_end(&mut headers)?;
        parse_matroska(&headers)
    } else {
        read_mp4(file)?
    };
    Ok(parsed.unwrap_or_default())
}

/// Reads an MP4 or MOV file's headers. Such a file consists of nested boxes, and the headers are in the `moov` box.
///
/// Browsers and some screen recorders make fragmented files, in which that box says little or nothing about the length,
/// as they write it first. Each part of the recording that follows has its own `moof` box.
fn read_mp4(mut file: File) -> Result<Option<(Metadata, Orientation)>> {
    let started = Instant::now();
    let (mut parsed, mut tracks) = (None, Vec::new());
    let (mut position, mut start) = (0u64, [0; 16]);
    while file.seek(SeekFrom::Start(position)).is_ok() && file.read_exact(&mut start).is_ok() {
        let Some((kind, header_len, len)) = box_header(&start) else { break };
        if kind == b"moov" || kind == b"moof" {
            let mut content = Vec::new();
            file.seek(SeekFrom::Start(position + header_len as u64))?;
            file.by_ref().take((len - header_len as u64).min(MAX_HEADERS_LEN)).read_to_end(&mut content)?;
            if kind == b"moof" {
                add_fragment(&content, &mut tracks);
            } else {
                (parsed, tracks) = (parse_moov(&content), fragmented_tracks(&content));
                if tracks.is_empty() {
                    return Ok(parsed);
                }
            }
        }
        if started.elapsed() > MAX_FRAGMENTS_TIME {
            tracks.clear();
            break;
        }
        position = position.saturating_add(len);
    }
    if let Some((metadata, _)) = &mut parsed {
        // A recording of a live stream might not start at 0.
        let start = tracks.iter().filter_map(|track| Some(track.start? / track.time_scale)).fold(f64::INFINITY, f64::min);
        let end = tracks.iter().map(|track| track.end / track.time_scale).fold(0.0, f64::max);
        metadata.duration = duration(end - start);
    }
    Ok(parsed)
}

fn parse_moov(moov: &[u8]) -> Option<(Metadata, Orientation)> {
    let (time_scale, length) = time_scale_and_length(find(boxes(moov), b"mvhd")?)?;
    let video = boxes(moov).filter(|(kind, _)| kind == b"trak").find_map(|(_, track)| {
        let handler = find(boxes(find(boxes(track), b"mdia")?), b"hdlr")?;
        if handler.get(8..12)? != b"vide" {
            return None;
        }
        // This ends with a matrix of 9 numbers that turns the pictures upright, and then their width and height,
        // which have 16 bits for a fraction.
        let tkhd = find(boxes(track), b"tkhd")?;
        let end: Vec<_> = tkhd.get(tkhd.len().checked_sub(44)?..)?.chunks_exact(4).map(number).collect();
        Some(((end[9] >> 16, end[10] >> 16), orientation(&end)))
    });
    Some(metadata(length.map(|length| length / time_scale), video))
}

/// Returns what a matrix does to the pictures. Its first two rows are (a, b, 0) and (c, d, 0),
/// and move what's at (x, y) to (ax + cy, bx + dy).
fn orientation(matrix: &[u64]) -> Orientation {
    let [a, b, c, d] = [0, 1, 3, 4].map(|index| i64::from(matrix[index] as i32));
    let is_mirrored = a * d < b * c;
    let quarter_turns = match if is_mirrored { (-a, -b) } else { (a, b) } {
        (0, 1..) => 1,
        (..=-1, _) => 2,
        (0, ..=-1) => 3,
        _ => 0,
    };
    (is_mirrored, quarter_turns)
}

/// Returns how many units of time an `mvhd` or `mdhd` box has per second, and the length that it tells, if it's known.
fn time_scale_and_length(header: &[u8]) -> Option<(f64, Option<f64>)> {
    let numbers = after_dates(header)?;
    // Version 1 has longer times.
    let length = numbers.get(4..if header[0] == 1 { 12 } else { 8 })?;
    let is_known = length.iter().any(|&byte| byte != 0xFF);
    Some((number(&numbers[..4]) as f64, is_known.then(|| number(length) as f64)))
}

/// Returns the part of an `mvhd`, `tkhd`, or `mdhd` box that comes after its version and two dates.
fn after_dates(header: &[u8]) -> Option<&[u8]> {
    header.get(if header.first()? == &1 { 20 } else { 12 }..)
}

/// The times of a track in a fragmented file, all in its own unit of time.
struct Track {
    id: u64,
    /// How many units there are per second.
    time_scale: f64,
    /// How long each picture or piece of sound lasts, unless a fragment says otherwise.
    sample_duration: u64,
    /// When the first fragment starts, if there is one yet.
    start: Option<f64>,
    /// When the last fragment ends.
    end: f64,
}

/// Returns the tracks that the fragments after a `moov` box belong to. If the file isn't fragmented, there are none.
fn fragmented_tracks(moov: &[u8]) -> Vec<Track> {
    let defaults = boxes(find(boxes(moov), b"mvex").unwrap_or_default()).filter(|(kind, _)| kind == b"trex");
    defaults.filter_map(|(_, trex)| {
        let id = number(trex.get(4..8)?);
        let has_id = |track| Some(number(after_dates(find(boxes(track), b"tkhd")?)?.get(..4)?) == id);
        let track = boxes(moov).find(|(kind, track)| kind == b"trak" && has_id(track) == Some(true))?.1;
        let (time_scale, length) = time_scale_and_length(find(boxes(find(boxes(track), b"mdia")?), b"mdhd")?)?;
        // The first part of the track can be outside of the fragments.
        let end = length.unwrap_or(0.0);
        let sample_duration = number(trex.get(12..16)?);
        Some(Track { id, time_scale, sample_duration, start: (end > 0.0).then_some(0.0), end })
    }).collect()
}

/// Adds the times in a `moof` box to those of the tracks that it has a part of.
fn add_fragment(moof: &[u8], tracks: &mut [Track]) -> Option<()> {
    for (_, part) in boxes(moof).filter(|(kind, _)| kind == b"traf") {
        // The flags tell which of the optional numbers are there.
        let tfhd = find(boxes(part), b"tfhd")?;
        let (flags, id) = (number(tfhd.get(1..4)?), number(tfhd.get(4..8)?));
        let track = tracks.iter_mut().find(|track| track.id == id)?;
        let mut sample_duration = track.sample_duration;
        if flags & 0x8 != 0 {
            let at = 8 + if flags & 0x1 != 0 { 8 } else { 0 } + if flags & 0x2 != 0 { 4 } else { 0 };
            sample_duration = number(tfhd.get(at..at + 4)?);
        }
        let mut time = track.end;
        if let Some(tfdt) = find(boxes(part), b"tfdt") {
            time = number(tfdt.get(4..if tfdt.first()? == &1 { 12 } else { 8 })?) as f64;
        }
        track.start.get_or_insert(time);
        for (_, trun) in boxes(part).filter(|(kind, _)| kind == b"trun") {
            let (flags, samples) = (number(trun.get(1..4)?), number(trun.get(4..8)?));
            if flags & 0x100 == 0 {
                time += samples as f64 * sample_duration as f64;
                continue;
            }
            // Each sample has up to four numbers here, and its duration comes first.
            let at = 8 + if flags & 0x1 != 0 { 4 } else { 0 } + if flags & 0x4 != 0 { 4 } else { 0 };
            let sample_len = (flags & 0xF00).count_ones() as usize * 4;
            let durations = trun.get(at..)?.chunks_exact(sample_len).take(samples as usize).map(|sample| number(&sample[..4]));
            time += durations.sum::<u64>() as f64;
        }
        track.end = track.end.max(time);
    }
    Some(())
}

/// Returns a box's kind, the length of its header, and the length of the whole box.
fn box_header(data: &[u8]) -> Option<(&[u8], usize, u64)> {
    let kind = data.get(4..8)?;
    let (header_len, len) = match number(&data[..4]) {
        0 => (8, u64::MAX), // It goes on until the end of the file.
        1 => (16, number(data.get(8..16)?)),
        len => (8, len),
    };
    (len >= header_len as u64).then_some((kind, header_len, len))
}

/// Splits data into boxes, and returns their kinds and contents.
fn boxes(mut data: &[u8]) -> impl Iterator<Item = (&[u8], &[u8])> {
    std::iter::from_fn(move || {
        let (kind, header_len, len) = box_header(data)?;
        let (this, rest) = data.split_at(usize::try_from(len).unwrap_or(usize::MAX).min(data.len()));
        data = rest;
        Some((kind, this.get(header_len..)?))
    })
}

// A WebM or Matroska file consists of nested elements with these ids. The headers come before all else.
const EBML: u64 = 0x1A45DFA3;
const SEGMENT: u64 = 0x18538067;
const INFO: u64 = 0x1549A966;
const TIMESTAMP_SCALE: u64 = 0x2AD7B1;
const DURATION: u64 = 0x4489;
const TRACKS: u64 = 0x1654AE6B;
const VIDEO: u64 = 0xE0;
const PIXEL_WIDTH: u64 = 0xB0;
const PIXEL_HEIGHT: u64 = 0xBA;
const DISPLAY_WIDTH: u64 = 0x54B0;
const DISPLAY_HEIGHT: u64 = 0x54BA;
const PROJECTION: u64 = 0x7670;
const PROJECTION_POSE_ROLL: u64 = 0x7675;

fn parse_matroska(headers: &[u8]) -> Option<(Metadata, Orientation)> {
    let segment = find(elements(headers), SEGMENT)?;
    let times = find(elements(segment), INFO)?;
    let duration = find(elements(times), DURATION).and_then(float);
    // The duration is in units of so many nanoseconds.
    let scale = find(elements(times), TIMESTAMP_SCALE).map_or(1_000_000, number);
    let seconds = duration.map(|duration| duration * scale as f64 / 1e9);

    let tracks = find(elements(segment), TRACKS)?;
    let video = elements(tracks).find_map(|(_, track)| {
        let video = find(elements(track), VIDEO)?;
        let value = |id| find(elements(video), id).map(number);
        let (width, height) = (value(PIXEL_WIDTH)?, value(PIXEL_HEIGHT)?);
        // If the pixels aren't square, these have the right aspect ratio, whatever their unit is.
        let shown = value(DISPLAY_WIDTH).zip(value(DISPLAY_HEIGHT)).filter(|&(width, height)| width > 0 && height > 0);
        let width = shown.map_or(width, |shown| height.saturating_mul(shown.0) / shown.1);
        // This turns the pictures counterclockwise, and is in degrees.
        let roll = find(elements(video), PROJECTION).and_then(|projection| find(elements(projection), PROJECTION_POSE_ROLL));
        let quarter_turns = roll.and_then(float).map_or(0.0, |roll| (-roll / 90.0).round().rem_euclid(4.0));
        Some(((width, height), (false, quarter_turns as u32)))
    });
    Some(metadata(seconds, video))
}

/// Splits data into elements, and returns their ids and contents.
fn elements(mut data: &[u8]) -> impl Iterator<Item = (u64, &[u8])> {
    // An id and a length both start with a bit that tells how many bytes they have. An id includes that bit.
    let next_number = |data: &mut &[u8]| {
        let len = data.first()?.leading_zeros() as usize + 1;
        let (this, rest) = (data.get(..len)?, data.get(len..)?);
        *data = rest;
        Some((number(this), 1 << (7 * len)))
    };
    std::iter::from_fn(move || {
        let (id, _) = next_number(&mut data)?;
        let (len, first_bit) = next_number(&mut data)?;
        let len = match len ^ first_bit {
            // All other bits are set if the length is unknown, e.g., in a live recording. Then we take the rest.
            len if len == first_bit - 1 => data.len(),
            len => usize::try_from(len).unwrap_or(usize::MAX).min(data.len()),
        };
        let (this, rest) = data.split_at(len);
        data = rest;
        Some((id, this))
    })
}

/// Returns the content of the first part with the given name.
fn find<'a, T: PartialEq<U>, U>(mut parts: impl Iterator<Item = (T, &'a [u8])>, name: U) -> Option<&'a [u8]> {
    parts.find(|(part, _)| *part == name).map(|(_, content)| content)
}

/// Reads a number that starts with its most important byte.
fn number(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0, |number, &byte| number << 8 | u64::from(byte))
}

fn float(bytes: &[u8]) -> Option<f64> {
    match bytes.len() {
        4 => Some(f32::from_be_bytes(bytes.try_into().ok()?).into()),
        _ => Some(f64::from_be_bytes(bytes.try_into().ok()?)),
    }
}

/// Puts together what we found: a video has the size of its stored pictures, and an orientation.
fn metadata(seconds: Option<f64>, video: Option<((u64, u64), Orientation)>) -> (Metadata, Orientation) {
    let (size, orientation) = video.unwrap_or_default();
    let (width, height) = turned(size, orientation);
    let video_size = u32::try_from(width).ok().zip(u32::try_from(height).ok());
    let video_size = video_size.filter(|&(width, height)| width > 0 && height > 0);
    (Metadata { duration: seconds.and_then(duration), video_size }, orientation)
}

fn duration(seconds: f64) -> Option<Duration> {
    Duration::try_from_secs_f64(seconds).ok().filter(|duration| !duration.is_zero())
}
