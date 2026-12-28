//! How long an audio file can play, from its frames rather than from what its header claims, so
//! that a price per minute can be reserved before the file goes to a provider.

use std::collections::BTreeMap;

use anyhow::{bail, ensure, Context, Result};

const CONVERT: &str = "convert it to mp3, or to 16-bit wav or flac";

/// An upper bound in whole seconds, rounded up as providers bill them.
pub fn seconds(file: &[u8]) -> Result<u64> {
    let length = match file {
        [b'R', b'I', b'F', b'F', _, _, _, _, b'W', b'A', b'V', b'E', ..] => wav(file),
        [b'f', b'L', b'a', b'C', ..] => flac(file),
        [b'O', b'g', b'g', b'S', ..] => ogg(file),
        [0x1a, 0x45, 0xdf, 0xa3, ..] => webm(file),
        [_, _, _, _, b'f', b't', b'y', b'p', ..] => mp4(file),
        _ => mp3(file),
    }?;
    ensure!(
        length.is_finite() && length > 0.0 && length < 1e9,
        "the audio file has no readable sound; {CONVERT}"
    );
    Ok(length.ceil() as u64)
}

/// The type of a file that `seconds` can measure, whatever its name says.
pub fn content_type(file: &[u8]) -> &'static str {
    match file {
        [b'R', b'I', b'F', b'F', ..] => "audio/wav",
        [b'f', b'L', b'a', b'C', ..] => "audio/flac",
        [b'O', b'g', b'g', b'S', ..] => "audio/ogg",
        [0x1a, 0x45, 0xdf, 0xa3, ..] => "audio/webm",
        [_, _, _, _, b'f', b't', b'y', b'p', ..] => "audio/mp4",
        _ => "audio/mpeg",
    }
}

fn le(bytes: &[u8]) -> u64 {
    bytes
        .iter()
        .rev()
        .fold(0, |total, byte| total << 8 | u64::from(*byte))
}

fn be(bytes: &[u8]) -> u64 {
    bytes
        .iter()
        .fold(0, |total, byte| total << 8 | u64::from(*byte))
}

fn wav(file: &[u8]) -> Result<f64> {
    let mut at = 12;
    while let Some(header) = file.get(at..at + 8) {
        let size = le(&header[4..]) as usize;
        if &header[..4] == b"fmt " {
            let format = file.get(at + 8..at + 24).context("damaged wav file")?;
            let mut kind = le(&format[..2]);
            if kind == 0xfffe {
                // The extended form names the real encoding further on.
                kind = le(file.get(at + 32..at + 34).context("damaged wav file")?);
            }
            // PCM, floating point, A-law and mu-law have a fixed size per second.
            ensure!(
                [1, 3, 6, 7].contains(&kind),
                "this wav file's encoding isn't supported; {CONVERT}"
            );
            let (channels, rate, bits) = (le(&format[2..4]), le(&format[4..8]), le(&format[14..]));
            let bytes = match kind {
                // Always one byte, whatever the header says.
                6 | 7 => 1,
                1 if [8, 16, 24, 32].contains(&bits) => bits / 8,
                3 if [32, 64].contains(&bits) => bits / 8,
                _ => bail!("damaged wav file"),
            };
            let per_second = rate * channels * bytes;
            ensure!(per_second > 0, "damaged wav file");
            // Streamed files don't know their size, so all of the bytes count as sound.
            return Ok(file.len() as f64 / per_second as f64);
        }
        at = at.saturating_add(8 + size + size % 2);
    }
    bail!("damaged wav file")
}

/// The length in bytes and seconds of the MPEG audio frame that starts here.
fn mpeg_frame(header: &[u8]) -> Option<(usize, f64)> {
    const RATES: [[u32; 15]; 5] = [
        [
            0, 32, 64, 96, 128, 160, 192, 224, 256, 288, 320, 352, 384, 416, 448,
        ],
        [
            0, 32, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 384,
        ],
        [
            0, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320,
        ],
        [
            0, 32, 48, 56, 64, 80, 96, 112, 128, 144, 160, 176, 192, 224, 256,
        ],
        [0, 8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160],
    ];
    let [0xff, second, third, _] = *header else {
        return None;
    };
    if second & 0xe0 != 0xe0 {
        return None;
    }
    let (version, layer) = (second >> 3 & 3, second >> 1 & 3);
    let first = version == 3;
    let table = match (first, layer) {
        (true, 3) => 0,
        (true, 2) => 1,
        (true, 1) => 2,
        (false, 3) => 3,
        (false, 1 | 2) => 4,
        _ => return None,
    };
    let bits = *RATES[table].get(usize::from(third >> 4))? * 1000;
    let divide = match version {
        3 => 1,
        2 => 2,
        0 => 4,
        _ => return None,
    };
    let rate = [44_100, 48_000, 32_000].get(usize::from(third >> 2 & 3))? / divide;
    let samples = match layer {
        3 => 384,
        1 if !first => 576,
        _ => 1152,
    };
    if bits == 0 {
        return None;
    }
    let padding = u32::from(third >> 1 & 1) * if layer == 3 { 4 } else { 1 };
    let slot = if layer == 3 { 4 } else { 1 };
    let length = samples / 8 / slot * bits / rate * slot + padding;
    Some((length as usize, f64::from(samples) / f64::from(rate)))
}

fn mp3(file: &[u8]) -> Result<f64> {
    let mut at = 0;
    while let Some([b'I', b'D', b'3', _, _, flags, a, b, c, d]) = file.get(at..at + 10) {
        let size = [a, b, c, d]
            .iter()
            .fold(0, |total, byte| total << 7 | usize::from(**byte & 0x7f));
        at += 10 + size + if flags & 0x10 == 0 { 0 } else { 10 };
    }
    let (mut length, mut frames, mut other) = (0.0, 0, 0);
    while at < file.len() {
        match file.get(at..at + 4).and_then(mpeg_frame) {
            Some((size, time)) => {
                length += time;
                frames += 1;
                at += size;
            }
            None => {
                other += 1;
                at += 1;
            }
        }
    }
    // Two frames in a row are unlikely in a file of another kind.
    ensure!(
        frames >= 2 && other * 2 < file.len(),
        "this audio format isn't supported; send flac, mp3, mp4, m4a, ogg, wav or webm"
    );
    // Whatever isn't a frame counts at the lowest rate of the format, 8 kbit/s.
    Ok(length + other as f64 / 1000.0)
}

fn flac(file: &[u8]) -> Result<f64> {
    // The stream's own sample rate, for frames that don't repeat it.
    let info = file.get(18..21).context("damaged flac file")?;
    let stream_rate = be(info) >> 4;
    let checksum = |bytes: &[u8]| {
        bytes.iter().fold(0_u8, |sum, byte| {
            (0..8).fold(sum ^ byte, |sum, _| {
                sum << 1 ^ if sum & 0x80 == 0 { 0 } else { 7 }
            })
        })
    };
    // Frames don't say how long they are, so look for their headers at every byte.
    let frame = |bytes: &[u8]| -> Option<f64> {
        if bytes[0] != 0xff || bytes.get(1)? & 0xfe != 0xf8 {
            return None;
        }
        let (block, rate) = (bytes.get(2)? >> 4, bytes[2] & 15);
        // The frame's number, written like a UTF-8 character.
        let number = match bytes.get(4)?.leading_ones() {
            0 => 1,
            ones @ 2..=7 => ones as usize,
            _ => return None,
        };
        let mut at = 4 + number;
        let mut read = |size: usize| {
            let value = be(bytes.get(at..at + size)?);
            at += size;
            Some(value)
        };
        let samples = match block {
            1 => 192,
            2..=5 => 576 << (block - 2),
            6 => read(1)? + 1,
            7 => read(2)? + 1,
            8..=15 => 256 << (block - 8),
            _ => return None,
        };
        let rate = match rate {
            0 => stream_rate,
            1 => 88_200,
            2 => 176_400,
            3 => 192_000,
            4 => 8_000,
            5 => 16_000,
            6 => 22_050,
            7 => 24_000,
            8 => 32_000,
            9 => 44_100,
            10 => 48_000,
            11 => 96_000,
            12 => read(1)? * 1000,
            13 => read(2)?,
            14 => read(2)? * 10,
            _ => return None,
        };
        let valid = rate > 0 && checksum(bytes.get(..at)?) == *bytes.get(at)?;
        valid.then_some(samples as f64 / rate as f64)
    };
    Ok((42..file.len()).filter_map(|at| frame(&file[at..])).sum())
}

/// The time that a packet of an Opus stream plays.
fn opus(packet: &[u8]) -> f64 {
    let Some(first) = packet.first() else {
        return 0.0;
    };
    let shape = first >> 3;
    let frame = match shape {
        0..=11 => [10.0, 20.0, 40.0, 60.0][usize::from(shape & 3)],
        12..=15 => [10.0, 20.0][usize::from(shape & 1)],
        _ => [2.5, 5.0, 10.0, 20.0][usize::from(shape & 3)],
    };
    let frames = match first & 3 {
        0 => 1,
        1 | 2 => 2,
        _ => packet.get(1).map_or(48, |second| second & 63),
    };
    // No packet is longer than this.
    (frame * f64::from(frames)).min(120.0) / 1000.0
}

/// What each packet of a stream plays.
#[derive(Clone, Copy)]
enum Codec {
    Opus,
    /// Seconds in the longest packet.
    Vorbis(f64),
}

impl Codec {
    /// Reads a Vorbis stream's first packet.
    fn vorbis(header: &[u8]) -> Result<Self> {
        let header = header.get(..30).context("damaged vorbis audio")?;
        let rate = le(&header[12..16]);
        ensure!(
            rate > 0 && header[..7] == *b"\x01vorbis",
            "damaged vorbis audio"
        );
        Ok(Self::Vorbis(
            (1_u64 << (header[28] >> 4)) as f64 / 2.0 / rate as f64,
        ))
    }

    fn time(self, packet: &[u8]) -> f64 {
        match self {
            Self::Opus => opus(packet),
            Self::Vorbis(longest) => longest,
        }
    }

    fn longest(self) -> f64 {
        match self {
            Self::Opus => 0.12,
            Self::Vorbis(longest) => longest,
        }
    }
}

fn ogg(file: &[u8]) -> Result<f64> {
    let mut streams: BTreeMap<u64, Codec> = BTreeMap::new();
    let (mut at, mut length) = (0, 0.0);
    while at < file.len() {
        let header = file.get(at..at + 27).context("damaged ogg file")?;
        ensure!(&header[..4] == b"OggS", "damaged ogg file");
        let (flags, serial, count) = (header[5], le(&header[14..18]), usize::from(header[26]));
        at += 27;
        let sizes = file.get(at..at + count).context("damaged ogg file")?;
        at += count;
        // A packet ends with the first size below 255. The rest of one from the page before
        // was counted there.
        let (mut start, mut size, mut fresh) = (at, 0, flags & 1 == 0);
        for (index, part) in sizes.iter().enumerate() {
            size += usize::from(*part);
            if *part == 255 && index + 1 < count {
                continue;
            }
            let packet = file.get(start..start + size).context("damaged ogg file")?;
            start += size;
            size = 0;
            if !std::mem::replace(&mut fresh, true) {
                continue;
            }
            if flags & 2 != 0 {
                let codec = if packet.starts_with(b"OpusHead") {
                    Codec::Opus
                } else if packet.starts_with(b"\x01vorbis") {
                    Codec::vorbis(packet)?
                } else {
                    bail!("only opus and vorbis sound is supported in ogg files; {CONVERT}");
                };
                streams.insert(serial, codec);
                continue;
            }
            let codec = streams.get(&serial).context("damaged ogg file")?;
            if !packet.starts_with(b"OpusTags") {
                length += codec.time(packet);
            }
        }
        at = start;
    }
    Ok(length)
}

fn webm(file: &[u8]) -> Result<f64> {
    /// Reads a number whose first byte says how many follow. None in it means unknown.
    fn number(file: &[u8], at: &mut usize, keep_marker: bool) -> Result<Option<u64>> {
        let first = *file.get(*at).context("damaged webm file")?;
        let size = first.leading_zeros() as usize + 1;
        ensure!(size <= 8, "damaged webm file");
        let bytes = file.get(*at..*at + size).context("damaged webm file")?;
        *at += size;
        let value = be(bytes);
        if keep_marker {
            return Ok(Some(value));
        }
        let most = (1_u64 << (7 * size)) - 1;
        Ok(Some(value & most).filter(|value| *value != most))
    }

    #[derive(Default)]
    struct Track {
        number: u64,
        kind: String,
        private: Vec<u8>,
    }

    let (mut at, mut tracks, mut length) = (0, Vec::<Track>::new(), 0.0);
    let mut codecs: BTreeMap<u64, Option<Codec>> = BTreeMap::new();
    while at < file.len() {
        let id = number(file, &mut at, true)?;
        let size = number(file, &mut at, false)?;
        // Walks into containers and over everything else: segments, clusters, block groups,
        // track lists and tracks.
        if let Some(0x1853_8067 | 0x1f43_b675 | 0xa0 | 0x1654_ae6b | 0xae) = id {
            if id == Some(0xae) {
                tracks.push(Track::default());
            }
            continue;
        }
        let end = size
            .and_then(|size| at.checked_add(usize::try_from(size).ok()?))
            .context("damaged webm file")?;
        // A recording that was cut off can end inside a block.
        let content = &file[at..end.min(file.len())];
        at = end;
        match (id, tracks.last_mut()) {
            (Some(0xd7), Some(track)) => track.number = be(content),
            (Some(0x86), Some(track)) => {
                track.kind = String::from_utf8_lossy(content).into_owned();
            }
            (Some(0x63a2), Some(track)) => track.private = content.to_vec(),
            (Some(0xa1 | 0xa3), _) => {
                if codecs.is_empty() {
                    for track in &tracks {
                        let codec = match track.kind.trim_end_matches('\0') {
                            "A_OPUS" => Some(Codec::Opus),
                            "A_VORBIS" => {
                                let start = track
                                    .private
                                    .windows(7)
                                    .position(|bytes| bytes == b"\x01vorbis")
                                    .context("damaged vorbis audio")?;
                                Some(Codec::vorbis(&track.private[start..])?)
                            }
                            kind if kind.starts_with("A_") => {
                                bail!("only opus and vorbis sound is supported in webm files; {CONVERT}")
                            }
                            _ => None,
                        };
                        codecs.insert(track.number, codec);
                    }
                }
                let mut inside = 0;
                let track = number(content, &mut inside, false)?.context("damaged webm file")?;
                let Some(codec) = codecs.get(&track).context("damaged webm file")? else {
                    continue;
                };
                let flags = *content.get(inside + 2).context("damaged webm file")?;
                let sound = &content[inside + 3..];
                length += if flags & 6 == 0 {
                    codec.time(sound)
                } else {
                    // Several packets share the block.
                    let more = sound.first().context("damaged webm file")?;
                    codec.longest() * (f64::from(*more) + 1.0)
                };
            }
            _ => {}
        }
    }
    Ok(length)
}

/// What one track of an MP4 file says about its sound.
#[derive(Default)]
struct Mp4Track {
    id: u64,
    sound: bool,
    time_scale: u64,
    /// In units of the time scale.
    claimed: u64,
    packets: u64,
    /// Samples per second as the decoder sees them.
    rate: Option<u64>,
}

fn mp4(file: &[u8]) -> Result<f64> {
    let mut tracks = Vec::new();
    let mut fragment = 0;
    boxes(file, &mut tracks, &mut fragment, 0)?;
    let mut longest = 0.0_f64;
    for track in tracks.iter().filter(|track| track.sound) {
        let rate = track.rate.with_context(|| {
            format!("only aac sound is supported in mp4 and m4a files; {CONVERT}")
        })?;
        ensure!(rate > 0 && track.time_scale > 0, "damaged mp4 file");
        let claimed = track.claimed as f64 / track.time_scale as f64;
        longest = longest
            .max(claimed)
            .max(track.packets as f64 * 1024.0 / rate as f64);
    }
    Ok(longest)
}

/// Collects the tracks in `data`, whose boxes can hold other boxes. `fragment` is the track that
/// the current fragment belongs to.
fn boxes(data: &[u8], tracks: &mut Vec<Mp4Track>, fragment: &mut u64, depth: usize) -> Result<()> {
    const DAMAGED: &str = "damaged mp4 file";
    ensure!(depth < 8, DAMAGED);
    let mut at = 0;
    while let Some(header) = data.get(at..at + 8) {
        let (mut size, mut start) = (be(&header[..4]), 8);
        if size == 1 {
            size = be(data.get(at + 8..at + 16).context(DAMAGED)?);
            start = 16;
        } else if size == 0 {
            size = (data.len() - at) as u64;
        }
        let end = usize::try_from(size)
            .ok()
            .and_then(|size| at.checked_add(size))
            .filter(|end| size >= start as u64 && *end <= data.len())
            .context(DAMAGED)?;
        let content = &data[at + start..end];
        let word = |at: usize, size: usize| {
            content
                .get(at..at.saturating_add(size))
                .map(be)
                .context(DAMAGED)
        };
        match &header[4..8] {
            b"trak" => {
                tracks.push(Mp4Track::default());
                boxes(content, tracks, fragment, depth + 1)?;
            }
            b"moov" | b"mdia" | b"minf" | b"stbl" | b"moof" | b"traf" => {
                boxes(content, tracks, fragment, depth + 1)?;
            }
            b"tfhd" => *fragment = word(4, 4)?,
            b"trun" => {
                let track = tracks.iter_mut().find(|track| track.id == *fragment);
                track.context(DAMAGED)?.packets += word(4, 4)?;
            }
            kind => {
                if let Some(track) = tracks.last_mut() {
                    // The second version of these has longer dates.
                    let long = content.first() == Some(&1);
                    match kind {
                        b"tkhd" => track.id = word(if long { 20 } else { 12 }, 4)?,
                        b"mdhd" => track.time_scale = word(if long { 20 } else { 12 }, 4)?,
                        b"hdlr" => track.sound |= word(8, 4)? == be(b"soun"),
                        b"stsd" if track.sound => track.rate = aac_rate(content),
                        b"stsz" | b"stz2" => track.packets = track.packets.max(word(8, 4)?),
                        b"stts" => {
                            let entries = content.get(8..).context(DAMAGED)?.as_chunks::<8>().0;
                            for entry in entries {
                                let time = be(&entry[..4]) * be(&entry[4..]);
                                track.claimed = track.claimed.saturating_add(time);
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
        at = end;
    }
    Ok(())
}

/// The sample rate in an AAC track's decoder settings. The one in the box around them can be
/// twice as high.
fn aac_rate(description: &[u8]) -> Option<u64> {
    const RATES: [u64; 13] = [
        96_000, 88_200, 64_000, 48_000, 44_100, 32_000, 24_000, 22_050, 16_000, 12_000, 11_025,
        8_000, 7_350,
    ];
    let find = |data: &[u8], name: &[u8]| {
        let position = data.windows(name.len()).position(|bytes| bytes == name)?;
        Some(position + name.len())
    };
    let sound = &description[find(description, b"mp4a")?..];
    let settings = &sound[find(sound, b"esds")? + 4..];
    let mut at = 0;
    loop {
        let tag = *settings.get(at)?;
        at += 1;
        let mut size = 0;
        loop {
            let byte = *settings.get(at)?;
            at += 1;
            size = size << 7 | usize::from(byte & 0x7f);
            if byte & 0x80 == 0 {
                break;
            }
        }
        match tag {
            // The stream, with optional parts that writers of these files leave out.
            3 if settings.get(at + 2)? & 0xe0 == 0 => at += 3,
            // The decoder. 0x40 is AAC.
            4 if *settings.get(at)? == 0x40 => at += 13,
            5 if size >= 2 => {
                let bits = be(settings.get(at..at + 2)?);
                let rate = usize::try_from(bits >> 7 & 15).ok()?;
                return RATES.get(rate).copied();
            }
            _ => return None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    macro_rules! file {
        ($name:literal) => {
            (
                $name,
                include_bytes!(concat!("../../tests/fixtures/audio/", $name)).as_slice(),
            )
        };
    }

    #[test]
    fn every_format_is_measured_from_its_sound() {
        // Each file plays for 2.3 seconds, plus what its encoder adds.
        for (name, file) in [
            file!("pcm.wav"),
            file!("tone.mp3"),
            file!("tone.flac"),
            file!("opus.ogg"),
            file!("vorbis.ogg"),
            file!("opus.webm"),
            file!("vorbis.webm"),
            file!("aac.m4a"),
            file!("fragments.mp4"),
        ] {
            assert_eq!(seconds(file).unwrap(), 3, "{name}");
        }
        for (name, file) in [file!("adpcm.wav"), file!("alac.m4a")] {
            let refusal = seconds(file).unwrap_err().to_string();
            assert!(refusal.contains("convert it"), "{name}: {refusal}");
        }
    }

    #[test]
    fn headers_that_claim_less_are_not_believed() {
        let mut wav = file!("pcm.wav").1.to_vec();
        wav[40..44].copy_from_slice(&[2, 0, 0, 0]);
        assert_eq!(seconds(&wav).unwrap(), 3);
        let mut flac = file!("tone.flac").1.to_vec();
        flac[21..26].copy_from_slice(&[0; 5]);
        assert_eq!(seconds(&flac).unwrap(), 3);
        // The time each frame of an MP4 file plays, set to nothing.
        let mut mp4 = file!("aac.m4a").1.to_vec();
        let times = mp4.windows(4).position(|name| name == b"stts").unwrap();
        mp4[times + 16..times + 20].copy_from_slice(&[0; 4]);
        assert_eq!(seconds(&mp4).unwrap(), 3);
        // The same with the other box that lists its packets.
        let sizes = mp4.windows(4).position(|name| name == b"stsz").unwrap();
        mp4[sizes..sizes + 4].copy_from_slice(b"stz2");
        assert_eq!(seconds(&mp4).unwrap(), 3);
        // Mu-law has one byte per sample, and no sample has 255 bits.
        let mut wide = file!("pcm.wav").1.to_vec();
        let as_law = |bits: u8| {
            wide[20] = 7;
            wide[34] = bits;
            seconds(&wide).unwrap()
        };
        assert_eq!([8, 64, 255].map(as_law), [5; 3]);
        wide[20] = 1;
        assert!(seconds(&wide).is_err());
    }

    #[test]
    fn damaged_and_unknown_files_are_refused_without_a_panic() {
        for (_, file) in [
            file!("pcm.wav"),
            file!("tone.mp3"),
            file!("tone.flac"),
            file!("opus.ogg"),
            file!("vorbis.webm"),
            file!("aac.m4a"),
            file!("fragments.mp4"),
        ] {
            for cut in 0..file.len().min(3_000) {
                let _ = seconds(&file[..cut]);
                let mut changed = file.to_vec();
                changed[cut] ^= 0xff;
                let _ = seconds(&changed);
            }
        }
        for file in [b"".as_slice(), b"Some text that is no audio file at all."] {
            assert!(seconds(file).is_err());
        }
        let nested = [&[0, 0, 0, 8][..], b"ftyp", &b"\0\0\0\0moov".repeat(100_000)].concat();
        assert!(seconds(&nested).is_err());
    }
}
