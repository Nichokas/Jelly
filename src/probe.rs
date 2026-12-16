use crate::scan::{MusicTags, Probe};
use serde_json::{Map, Value, json};
use std::borrow::Cow;
use std::io::{Read, Seek, SeekFrom};

const MAX_MOOV_BYTES: usize = 16 * 1024 * 1024;
const MAX_TOP_BOXES: usize = 64;
const MAX_STREAMS: usize = 128;
const MAX_RBSP_BYTES: usize = 4096;
const MAX_FLAC_BLOCKS: usize = 64;
const MAX_VORBIS_COMMENT_BYTES: usize = 1024 * 1024;
const MAX_EBML_HEADER_BYTES: usize = 64 * 1024;
const MAX_MKV_SECTION_BYTES: usize = 4 * 1024 * 1024;
const MAX_MKV_TOP_ELEMENTS: usize = 64;
const MAX_MKV_SEEK_ENTRIES: usize = 64;
const MAX_MKV_SEEK_HEADS: usize = 4;
const MKV_INITIAL_READ: usize = 16 * 1024;
const MAX_ID3V2_BYTES: usize = 2 * 1024 * 1024;
const MAX_ID3V2_FRAMES: usize = 256;
const MP3_INITIAL_READ: usize = 16 * 1024;
const MP3_SYNC_SCAN_LIMIT: usize = 4096;

pub(crate) fn fast_probe<R: Read + Seek>(
    reader: &mut R,
    container: &str,
    read_music_tags: bool,
) -> Option<Probe> {
    match container {
        "mp4" | "m4v" | "m4a" | "m4b" | "mov" => probe_isobmff(reader, read_music_tags),
        "flac" => probe_flac(reader, read_music_tags),
        "mkv" | "mka" | "webm" => probe_matroska(reader, read_music_tags),
        "mp3" => probe_mp3(reader, read_music_tags),
        _ => None,
    }
}

fn av_rescale_rnd(a: u64, b: u64, c: u64) -> Option<u64> {
    if c == 0 {
        return None;
    }
    let num = u128::from(a).checked_mul(u128::from(b))?;
    let rounded = num.checked_add(u128::from(c) / 2)? / u128::from(c);
    u64::try_from(rounded).ok()
}

fn gcd(mut a: u64, mut b: u64) -> u64 {
    while b != 0 {
        let t = a % b;
        a = b;
        b = t;
    }
    a
}

/// Faithful port of FFmpeg's `av_reduce` for positive rationals (`num / den` with both <= `max`).
fn av_reduce(num: u64, den: u64, max: u64) -> Option<(u64, u64)> {
    if num == 0 || den == 0 || max == 0 {
        return None;
    }
    let g = gcd(num, den);
    let num = num / g;
    let den = den / g;
    if num <= max && den <= max {
        return Some((num, den));
    }
    let mut a0 = (0u64, 1u64);
    let mut a1 = (1u64, 0u64);
    let mut n = num;
    let mut d = den;
    while d != 0 {
        let x = n / d;
        let next_n = n - d * x;
        let a2n = x.checked_mul(a1.0).and_then(|v| v.checked_add(a0.0));
        let a2d = x.checked_mul(a1.1).and_then(|v| v.checked_add(a0.1));
        if a2n.is_none_or(|v| v > max) || a2d.is_none_or(|v| v > max) {
            let mut clamped = max;
            if let Some(q) = (max - a0.0).checked_div(a1.0) {
                clamped = clamped.min(q);
            }
            if let Some(q) = (max - a0.1).checked_div(a1.1) {
                clamped = clamped.min(q);
            }
            let sn = clamped.checked_mul(a1.0)?.checked_add(a0.0)?;
            let sd = clamped.checked_mul(a1.1)?.checked_add(a0.1)?;
            let e_semi = u128::from(num)
                .checked_mul(u128::from(sd))?
                .abs_diff(u128::from(den).checked_mul(u128::from(sn))?);
            let e_prev = u128::from(num)
                .checked_mul(u128::from(a1.1))?
                .abs_diff(u128::from(den).checked_mul(u128::from(a1.0))?);
            if a1.1 == 0
                || e_semi.checked_mul(u128::from(a1.1))? < e_prev.checked_mul(u128::from(sd))?
            {
                a1 = (sn, sd);
            }
            break;
        }
        a0 = a1;
        a1 = (a2n?, a2d?);
        n = d;
        d = next_n;
    }
    if a1.0 == 0 || a1.1 == 0 {
        return None;
    }
    Some(a1)
}

fn duration_ticks_from_us(us: u64) -> Option<i64> {
    let ticks = i64::try_from(us).ok()?.checked_mul(10)?;
    (ticks >= 0).then_some(ticks)
}

#[allow(clippy::too_many_arguments)]
fn build_stream_json_full(
    kind: &str,
    index: i64,
    codec: &str,
    title: Option<&str>,
    language: Option<&str>,
    is_default: bool,
    is_forced: bool,
    is_hearing_impaired: bool,
    width: Option<i32>,
    height: Option<i32>,
    pix_fmt: Option<&str>,
    profile: Option<&str>,
    bit_rate: Option<i32>,
    bit_depth: Option<i32>,
    frame_rate: Option<f64>,
    channels: Option<i32>,
    channel_layout: Option<&str>,
    sample_rate: Option<i32>,
) -> Value {
    json!({
        "Type": kind,
        "Index": index,
        "Codec": codec,
        "Title": title,
        "Language": language,
        "IsDefault": is_default,
        "IsForced": is_forced,
        "IsHearingImpaired": is_hearing_impaired,
        "IsExternal": false,
        "IsInterlaced": false,
        "Width": width,
        "Height": height,
        "PixelFormat": pix_fmt,
        "Profile": profile,
        "BitRate": bit_rate,
        "BitDepth": bit_depth,
        "AverageFrameRate": frame_rate,
        "RealFrameRate": frame_rate,
        "Channels": channels,
        "ChannelLayout": channel_layout,
        "SampleRate": sample_rate,
    })
}

#[allow(clippy::too_many_arguments)]
fn build_stream_json(
    kind: &str,
    index: i64,
    codec: &str,
    language: Option<&str>,
    is_default: bool,
    width: Option<i32>,
    height: Option<i32>,
    pix_fmt: Option<&str>,
    profile: Option<&str>,
    bit_rate: Option<i32>,
    bit_depth: Option<i32>,
    frame_rate: Option<f64>,
    channels: Option<i32>,
    channel_layout: Option<&str>,
    sample_rate: Option<i32>,
) -> Value {
    build_stream_json_full(
        kind,
        index,
        codec,
        None,
        language,
        is_default,
        false,
        false,
        width,
        height,
        pix_fmt,
        profile,
        bit_rate,
        bit_depth,
        frame_rate,
        channels,
        channel_layout,
        sample_rate,
    )
}

fn read_u16_be(buf: &[u8], off: usize) -> Option<u16> {
    let bytes: [u8; 2] = buf.get(off..off + 2)?.try_into().ok()?;
    Some(u16::from_be_bytes(bytes))
}

fn read_u32_be(buf: &[u8], off: usize) -> Option<u32> {
    let bytes: [u8; 4] = buf.get(off..off + 4)?.try_into().ok()?;
    Some(u32::from_be_bytes(bytes))
}

fn read_i32_be(buf: &[u8], off: usize) -> Option<i32> {
    let bytes: [u8; 4] = buf.get(off..off + 4)?.try_into().ok()?;
    Some(i32::from_be_bytes(bytes))
}

fn read_u64_be(buf: &[u8], off: usize) -> Option<u64> {
    let bytes: [u8; 8] = buf.get(off..off + 8)?.try_into().ok()?;
    Some(u64::from_be_bytes(bytes))
}

fn read_i64_be(buf: &[u8], off: usize) -> Option<i64> {
    let bytes: [u8; 8] = buf.get(off..off + 8)?.try_into().ok()?;
    Some(i64::from_be_bytes(bytes))
}

fn read_u32_le(buf: &[u8], off: usize) -> Option<u32> {
    let bytes: [u8; 4] = buf.get(off..off + 4)?.try_into().ok()?;
    Some(u32::from_le_bytes(bytes))
}

// ============================================================================
// Bitstream Reader & RBSP Utilities
// ============================================================================

struct BitReader<'a> {
    data: &'a [u8],
    bit_pos: usize,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, bit_pos: 0 }
    }

    fn remaining_bits(&self) -> usize {
        self.data
            .len()
            .saturating_mul(8)
            .saturating_sub(self.bit_pos)
    }

    fn read_bit(&mut self) -> Option<u8> {
        let byte_idx = self.bit_pos >> 3;
        let bit_idx = 7 - (self.bit_pos & 7);
        let byte = *self.data.get(byte_idx)?;
        self.bit_pos += 1;
        Some((byte >> bit_idx) & 1)
    }

    fn read_bits(&mut self, n: u8) -> Option<u32> {
        if n == 0 {
            return Some(0);
        }
        if n > 32 || self.remaining_bits() < n as usize {
            return None;
        }
        let mut val = 0u32;
        for _ in 0..n {
            val = (val << 1) | u32::from(self.read_bit()?);
        }
        Some(val)
    }

    fn skip_bits(&mut self, n: usize) -> Option<()> {
        if self.remaining_bits() < n {
            return None;
        }
        self.bit_pos = self.bit_pos.checked_add(n)?;
        Some(())
    }

    fn read_ue(&mut self) -> Option<u32> {
        let mut leading_zeros = 0u8;
        while self.read_bit()? == 0 {
            leading_zeros += 1;
            if leading_zeros > 31 {
                return None;
            }
        }
        if leading_zeros == 0 {
            return Some(0);
        }
        let suffix = self.read_bits(leading_zeros)?;
        (1u32.checked_shl(u32::from(leading_zeros))?)
            .checked_sub(1)?
            .checked_add(suffix)
    }

    fn read_se(&mut self) -> Option<i32> {
        let code = self.read_ue()?;
        let mag = i32::try_from((code + 1) >> 1).ok()?;
        if code & 1 == 1 { Some(mag) } else { Some(-mag) }
    }
}

fn rbsp_from_nal(nal_body: &[u8]) -> Option<Vec<u8>> {
    if nal_body.len() > MAX_RBSP_BYTES {
        return None;
    }
    let mut rbsp = Vec::with_capacity(nal_body.len());
    let mut zeros = 0u32;
    for &b in nal_body {
        if zeros >= 2 && b == 0x03 {
            zeros = 0;
            continue;
        }
        rbsp.push(b);
        if b == 0 {
            zeros += 1;
        } else {
            zeros = 0;
        }
    }
    Some(rbsp)
}

// ============================================================================
// ISO BMFF (MP4 / M4V / M4A / M4B / MOV)
// ============================================================================

struct BoxIter<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> BoxIter<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }
}

impl<'a> Iterator for BoxIter<'a> {
    type Item = Option<([u8; 4], &'a [u8])>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.pos == self.data.len() {
            return None;
        }
        if self.pos + 8 > self.data.len() {
            self.pos = self.data.len();
            return Some(None);
        }
        let Some(size32) = read_u32_be(self.data, self.pos) else {
            self.pos = self.data.len();
            return Some(None);
        };
        let box_type: [u8; 4] = self.data[self.pos + 4..self.pos + 8].try_into().ok()?;
        let (hdr_len, box_size) = if size32 == 1 {
            let Some(size64) = read_u64_be(self.data, self.pos + 8) else {
                self.pos = self.data.len();
                return Some(None);
            };
            let Ok(sz) = usize::try_from(size64) else {
                self.pos = self.data.len();
                return Some(None);
            };
            (16usize, sz)
        } else if size32 == 0 {
            (8usize, self.data.len() - self.pos)
        } else {
            (8usize, size32 as usize)
        };
        if box_size < hdr_len || self.pos.checked_add(box_size)? > self.data.len() {
            self.pos = self.data.len();
            return Some(None);
        }
        let payload = &self.data[self.pos + hdr_len..self.pos + box_size];
        self.pos += box_size;
        Some(Some((box_type, payload)))
    }
}

fn read_moov<R: Read + Seek>(reader: &mut R, read_music_tags: bool) -> Option<Vec<u8>> {
    let mut pos = 0u64;
    let mut moov: Option<Vec<u8>> = None;
    let mut hdr = [0u8; 8];

    for idx in 0..MAX_TOP_BOXES {
        let n = read_exact_or_eof(reader, &mut hdr)?;
        if n == 0 {
            break;
        }
        if n < 8 {
            return None;
        }
        let size32 = u32::from_be_bytes(hdr[0..4].try_into().ok()?);
        let box_type: [u8; 4] = hdr[4..8].try_into().ok()?;

        if idx == 0
            && !matches!(
                &box_type,
                b"ftyp" | b"moov" | b"mdat" | b"free" | b"skip" | b"wide" | b"pnot" | b"uuid"
            )
        {
            return None;
        }

        let (hdr_len, payload_len) = if size32 == 1 {
            let mut ext = [0u8; 8];
            reader.read_exact(&mut ext).ok()?;
            let size64 = u64::from_be_bytes(ext);
            if size64 < 16 {
                return None;
            }
            (16u64, size64 - 16)
        } else if size32 == 0 {
            let end = reader.seek(SeekFrom::End(0)).ok()?;
            reader.seek(SeekFrom::Start(pos.checked_add(8)?)).ok()?;
            (8u64, end.checked_sub(pos.checked_add(8)?)?)
        } else if size32 >= 8 {
            (8u64, u64::from(size32 - 8))
        } else {
            return None;
        };

        match &box_type {
            b"moof" | b"sidx" => return None,
            b"meta" | b"udta" if read_music_tags => return None,
            b"moov" => {
                if moov.is_some() || payload_len > MAX_MOOV_BYTES as u64 {
                    return None;
                }
                let mut buf = vec![0u8; payload_len as usize];
                reader.read_exact(&mut buf).ok()?;
                moov = Some(buf);
                if !read_music_tags {
                    return moov;
                }
            }
            _ => {
                let skip = i64::try_from(payload_len).ok()?;
                reader.seek(SeekFrom::Current(skip)).ok()?;
            }
        }
        pos = pos.checked_add(hdr_len)?.checked_add(payload_len)?;
    }
    moov
}

fn read_exact_or_eof<R: Read>(reader: &mut R, buf: &mut [u8]) -> Option<usize> {
    let mut total = 0;
    while total < buf.len() {
        match reader.read(&mut buf[total..]) {
            Ok(0) => return Some(total),
            Ok(n) => total += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return None,
        }
    }
    Some(total)
}

fn probe_isobmff<R: Read + Seek>(reader: &mut R, read_music_tags: bool) -> Option<Probe> {
    let moov = read_moov(reader, read_music_tags)?;

    let mut mvhd_timescale: Option<u32> = None;
    let mut traks: Vec<&[u8]> = Vec::new();
    let mut udta: Option<&[u8]> = None;

    for item in BoxIter::new(&moov) {
        let (box_type, payload) = item?;
        match &box_type {
            b"mvex" | b"meta" => return None,
            b"mvhd" => {
                let version = *payload.first()?;
                let ts = match version {
                    0 => read_u32_be(payload, 12)?,
                    1 => read_u32_be(payload, 20)?,
                    _ => return None,
                };
                if ts == 0 {
                    return None;
                }
                mvhd_timescale = Some(ts);
            }
            b"trak" => {
                if traks.len() >= MAX_STREAMS {
                    return None;
                }
                traks.push(payload);
            }
            b"udta" => {
                if udta.is_some() {
                    return None;
                }
                udta = Some(payload);
            }
            _ => {}
        }
    }

    let mvhd_timescale = mvhd_timescale?;
    if traks.is_empty() {
        return None;
    }

    let music = if let Some(udta_data) = udta {
        parse_moov_udta(udta_data, read_music_tags)?
    } else {
        MusicTags::default()
    };

    let mut streams = Vec::with_capacity(traks.len());
    let mut max_duration_us = 0u64;

    for (idx, trak) in traks.iter().enumerate() {
        let (stream, dur_us) = parse_trak(trak, idx as i64, mvhd_timescale)?;
        if dur_us > max_duration_us {
            max_duration_us = dur_us;
        }
        streams.push(stream);
    }

    let duration_ticks = if max_duration_us > 0 {
        duration_ticks_from_us(max_duration_us)
    } else {
        None
    };

    Some(Probe {
        music,
        duration_ticks,
        streams: serde_json::to_string(&streams).ok()?,
    })
}

fn parse_moov_udta(udta: &[u8], read_music_tags: bool) -> Option<MusicTags> {
    let mut tags = Map::new();
    for item in BoxIter::new(udta) {
        let (box_type, payload) = item?;
        if &box_type != b"meta" {
            if read_music_tags {
                return None;
            }
            continue;
        }
        // `meta` is a FullBox (4 bytes version/flags followed by child boxes).
        if payload.len() < 4 {
            return None;
        }
        let mut hdlr_is_mdir = false;
        let mut ilst: Option<&[u8]> = None;
        for child in BoxIter::new(&payload[4..]) {
            let (ctype, cpayload) = child?;
            match &ctype {
                b"hdlr" => {
                    if cpayload.get(8..12) == Some(b"mdir") {
                        hdlr_is_mdir = true;
                    }
                }
                b"ilst" => ilst = Some(cpayload),
                _ => {}
            }
        }
        let Some(ilst_data) = ilst else {
            if read_music_tags {
                return None;
            }
            continue;
        };
        if !hdlr_is_mdir {
            return None;
        }
        for atom in BoxIter::new(ilst_data) {
            let (atype, apayload) = atom?;
            if &atype == b"covr" {
                // Embedded cover art produces an EmbeddedImage video stream in ffprobe.
                return None;
            }
            if !read_music_tags {
                continue;
            }
            match &atype {
                b"----" | b"gnre" => return None,
                b"\xa9nam" => {
                    let s = parse_ilst_utf8(apayload)?;
                    tags.insert("title".into(), Value::String(s));
                }
                b"\xa9ART" => {
                    let s = parse_ilst_utf8(apayload)?;
                    tags.insert("artist".into(), Value::String(s));
                }
                b"aART" => {
                    let s = parse_ilst_utf8(apayload)?;
                    tags.insert("album_artist".into(), Value::String(s));
                }
                b"\xa9alb" => {
                    let s = parse_ilst_utf8(apayload)?;
                    tags.insert("album".into(), Value::String(s));
                }
                b"\xa9gen" => {
                    let s = parse_ilst_utf8(apayload)?;
                    tags.insert("genre".into(), Value::String(s));
                }
                b"\xa9day" => {
                    let s = parse_ilst_utf8(apayload)?;
                    tags.insert("date".into(), Value::String(s));
                }
                b"trkn" => {
                    let n = parse_ilst_pair_first(apayload)?;
                    if n > 0 {
                        tags.insert("track".into(), Value::String(n.to_string()));
                    }
                }
                b"disk" => {
                    let n = parse_ilst_pair_first(apayload)?;
                    if n > 0 {
                        tags.insert("disc".into(), Value::String(n.to_string()));
                    }
                }
                _ => {}
            }
        }
    }
    if read_music_tags {
        Some(MusicTags::parse(&Value::Object(tags)))
    } else {
        Some(MusicTags::default())
    }
}

fn parse_ilst_data(atom_payload: &[u8]) -> Option<(u32, &[u8])> {
    let mut found: Option<(u32, &[u8])> = None;
    for child in BoxIter::new(atom_payload) {
        let (ctype, cpayload) = child?;
        if &ctype == b"data" {
            if found.is_some() || cpayload.len() < 8 {
                return None;
            }
            let type_indicator = read_u32_be(cpayload, 0)?;
            found = Some((type_indicator, &cpayload[8..]));
        }
    }
    found
}

fn parse_ilst_utf8(atom_payload: &[u8]) -> Option<String> {
    let (ty, data) = parse_ilst_data(atom_payload)?;
    if ty != 1 {
        return None;
    }
    std::str::from_utf8(data).ok().map(str::to_owned)
}

fn parse_ilst_pair_first(atom_payload: &[u8]) -> Option<u16> {
    let (ty, data) = parse_ilst_data(atom_payload)?;
    if ty != 0 || data.len() < 4 {
        return None;
    }
    read_u16_be(data, 2)
}

struct ElstEntry {
    segment_duration: u64,
    media_time: i64,
    media_rate: u32,
}

fn parse_elst(payload: &[u8]) -> Option<ElstEntry> {
    let version = *payload.first()?;
    let count = read_u32_be(payload, 4)?;
    if count != 1 {
        return None;
    }
    match version {
        0 => Some(ElstEntry {
            segment_duration: u64::from(read_u32_be(payload, 8)?),
            media_time: i64::from(read_i32_be(payload, 12)?),
            media_rate: read_u32_be(payload, 16)?,
        }),
        1 => Some(ElstEntry {
            segment_duration: read_u64_be(payload, 8)?,
            media_time: read_i64_be(payload, 16)?,
            media_rate: read_u32_be(payload, 24)?,
        }),
        _ => None,
    }
}

fn decode_iso639_lang(code: u16) -> Option<[u8; 3]> {
    let c1 = ((code >> 10) & 0x1f) as u8;
    let c2 = ((code >> 5) & 0x1f) as u8;
    let c3 = (code & 0x1f) as u8;
    if (1..=26).contains(&c1) && (1..=26).contains(&c2) && (1..=26).contains(&c3) {
        Some([c1 + 0x60, c2 + 0x60, c3 + 0x60])
    } else {
        None
    }
}

fn parse_trak(trak: &[u8], index: i64, mvhd_timescale: u32) -> Option<(Value, u64)> {
    let mut tkhd_flags: Option<u32> = None;
    let mut elst: Option<ElstEntry> = None;
    let mut mdia: Option<&[u8]> = None;

    for item in BoxIter::new(trak) {
        let (box_type, payload) = item?;
        match &box_type {
            b"udta" | b"meta" | b"tref" => return None,
            b"tkhd" => {
                if payload.len() < 4 {
                    return None;
                }
                let flags = u32::from_be_bytes([0, payload[1], payload[2], payload[3]]);
                tkhd_flags = Some(flags);
            }
            b"edts" => {
                for edts_child in BoxIter::new(payload) {
                    let (etype, epayload) = edts_child?;
                    if &etype == b"elst" {
                        if elst.is_some() {
                            return None;
                        }
                        elst = Some(parse_elst(epayload)?);
                    }
                }
            }
            b"mdia" => mdia = Some(payload),
            _ => {}
        }
    }

    let is_default = (tkhd_flags? & 0x000001) != 0;
    let mdia = mdia?;

    let mut mdhd: Option<(u32, u64, [u8; 3])> = None;
    let mut handler: Option<[u8; 4]> = None;
    let mut minf: Option<&[u8]> = None;

    for item in BoxIter::new(mdia) {
        let (box_type, payload) = item?;
        match &box_type {
            b"mdhd" => {
                let version = *payload.first()?;
                let (ts, dur, lang_code) = match version {
                    0 => (
                        read_u32_be(payload, 12)?,
                        u64::from(read_u32_be(payload, 16)?),
                        read_u16_be(payload, 20)?,
                    ),
                    1 => (
                        read_u32_be(payload, 20)?,
                        read_u64_be(payload, 24)?,
                        read_u16_be(payload, 32)?,
                    ),
                    _ => return None,
                };
                if ts == 0 || dur == 0 {
                    return None;
                }
                let lang = decode_iso639_lang(lang_code)?;
                mdhd = Some((ts, dur, lang));
            }
            b"hdlr" => {
                let h: [u8; 4] = payload.get(8..12)?.try_into().ok()?;
                handler = Some(h);
            }
            b"minf" => minf = Some(payload),
            _ => {}
        }
    }

    let (mdhd_timescale, mdhd_duration, lang_bytes) = mdhd?;
    let language = std::str::from_utf8(&lang_bytes).ok()?;
    let handler = handler?;
    if !matches!(&handler, b"vide" | b"soun") {
        return None;
    }

    let mut stbl: Option<&[u8]> = None;
    for item in BoxIter::new(minf?) {
        let (box_type, payload) = item?;
        if &box_type == b"stbl" {
            stbl = Some(payload);
        }
    }
    let stbl = stbl?;

    let mut stsd: Option<&[u8]> = None;
    let mut stts: Option<&[u8]> = None;
    let mut stsz: Option<&[u8]> = None;

    for item in BoxIter::new(stbl) {
        let (box_type, payload) = item?;
        match &box_type {
            b"stsd" => stsd = Some(payload),
            b"stts" => stts = Some(payload),
            b"stsz" => stsz = Some(payload),
            b"stz2" => return None,
            _ => {}
        }
    }

    let (stts_entries, stts_samples, stts_duration, first_delta) = parse_stts(stts?)?;
    if stts_samples == 0 || stts_duration == 0 || stts_duration != mdhd_duration {
        return None;
    }

    let (stsz_samples, total_bytes) = parse_stsz(stsz?)?;
    if stsz_samples == 0 || stsz_samples != stts_samples || total_bytes == 0 {
        return None;
    }

    let bit_rate_u128 = u128::from(total_bytes)
        .checked_mul(8)?
        .checked_mul(u128::from(mdhd_timescale))?
        / u128::from(stts_duration);
    let bit_rate = i32::try_from(bit_rate_u128).ok().filter(|&v| v > 0)?;

    // Parse single stsd entry
    let stsd = stsd?;
    if read_u32_be(stsd, 4)? != 1 {
        return None;
    }
    let mut stsd_iter = BoxIter::new(stsd.get(8..)?);
    let (entry_type, entry_payload) = stsd_iter.next()??;

    match &handler {
        b"vide" => {
            // Require constant frame rate with at least 2 frames for exact avg_frame_rate / r_frame_rate parity.
            if stts_entries != 1 || stts_samples < 2 || first_delta == 0 {
                return None;
            }
            let track_dur_us = match elst {
                None => av_rescale_rnd(mdhd_duration, 1_000_000, u64::from(mdhd_timescale))?,
                Some(e) => {
                    if e.media_rate != 0x0001_0000 || e.media_time < 0 {
                        return None;
                    }
                    // Allow standard B-frame initial composition delay (up to 8 frames).
                    if (e.media_time as u64) > u64::from(first_delta).saturating_mul(8) {
                        return None;
                    }
                    let mdhd_us =
                        av_rescale_rnd(mdhd_duration, 1_000_000, u64::from(mdhd_timescale))?;
                    let seg_us =
                        av_rescale_rnd(e.segment_duration, 1_000_000, u64::from(mvhd_timescale))?;
                    if seg_us.abs_diff(mdhd_us) > 2_000 {
                        return None;
                    }
                    mdhd_us
                }
            };

            let video = parse_video_sample_entry(&entry_type, entry_payload)?;
            let g = gcd(u64::from(mdhd_timescale), u64::from(first_delta));
            let fps_num = u64::from(mdhd_timescale) / g;
            let fps_den = u64::from(first_delta) / g;
            let fps = (fps_num as f64) / (fps_den as f64);
            if !fps.is_finite() || fps <= 0.0 {
                return None;
            }

            let stream = build_stream_json(
                "Video",
                index,
                video.codec,
                Some(language),
                is_default,
                Some(video.width),
                Some(video.height),
                Some(video.pix_fmt),
                Some(video.profile),
                Some(bit_rate),
                video.bit_depth,
                Some(fps),
                None,
                None,
                None,
            );
            Some((stream, track_dur_us))
        }
        b"soun" => {
            let track_dur_us = match elst {
                None => av_rescale_rnd(mdhd_duration, 1_000_000, u64::from(mdhd_timescale))?,
                Some(e) => {
                    if e.media_rate != 0x0001_0000 || e.media_time < 0 {
                        return None;
                    }
                    let eff = mdhd_duration.checked_sub(e.media_time as u64)?;
                    if eff == 0 {
                        return None;
                    }
                    let eff_us = av_rescale_rnd(eff, 1_000_000, u64::from(mdhd_timescale))?;
                    let seg_us =
                        av_rescale_rnd(e.segment_duration, 1_000_000, u64::from(mvhd_timescale))?;
                    if seg_us.abs_diff(eff_us) > 2_000 {
                        return None;
                    }
                    eff_us
                }
            };

            let audio = parse_audio_sample_entry(&entry_type, entry_payload)?;
            let stream = build_stream_json(
                "Audio",
                index,
                audio.codec,
                Some(language),
                is_default,
                None,
                None,
                None,
                Some(audio.profile),
                Some(bit_rate),
                None,
                None,
                Some(audio.channels),
                Some(audio.channel_layout),
                Some(audio.sample_rate),
            );
            Some((stream, track_dur_us))
        }
        _ => None,
    }
}

fn parse_stts(payload: &[u8]) -> Option<(u32, u64, u64, u32)> {
    let count = read_u32_be(payload, 4)?;
    let entries_bytes = (count as usize).checked_mul(8)?;
    if payload.len() < 8usize.checked_add(entries_bytes)? {
        return None;
    }
    let mut total_samples = 0u64;
    let mut total_duration = 0u64;
    let mut first_delta = 0u32;
    for i in 0..count as usize {
        let off = 8 + i * 8;
        let sample_count = read_u32_be(payload, off)?;
        let sample_delta = read_u32_be(payload, off + 4)?;
        if i == 0 {
            first_delta = sample_delta;
        }
        total_samples = total_samples.checked_add(u64::from(sample_count))?;
        let d = u64::from(sample_count).checked_mul(u64::from(sample_delta))?;
        total_duration = total_duration.checked_add(d)?;
    }
    Some((count, total_samples, total_duration, first_delta))
}

fn parse_stsz(payload: &[u8]) -> Option<(u64, u64)> {
    let sample_size = read_u32_be(payload, 4)?;
    let sample_count = read_u32_be(payload, 8)?;
    if sample_size != 0 {
        let total = u64::from(sample_size).checked_mul(u64::from(sample_count))?;
        return Some((u64::from(sample_count), total));
    }
    let table_bytes = (sample_count as usize).checked_mul(4)?;
    let table = payload.get(12..12usize.checked_add(table_bytes)?)?;
    let mut total = 0u64;
    for &chunk in table.as_chunks::<4>().0 {
        let sz = u32::from_be_bytes(chunk);
        total = total.checked_add(u64::from(sz))?;
    }
    Some((u64::from(sample_count), total))
}

// ============================================================================
// Video Sample Entries (H.264 avc1/avcC & HEVC hvc1/hev1/hvcC)
// ============================================================================

struct VideoInfo {
    codec: &'static str,
    width: i32,
    height: i32,
    pix_fmt: &'static str,
    profile: &'static str,
    bit_depth: Option<i32>,
}

fn parse_video_sample_entry(entry_type: &[u8; 4], payload: &[u8]) -> Option<VideoInfo> {
    if payload.len() < 78 {
        return None;
    }
    let stsd_width = i32::from(read_u16_be(payload, 24)?);
    let stsd_height = i32::from(read_u16_be(payload, 26)?);
    let children = &payload[78..];

    let mut avcc: Option<&[u8]> = None;
    let mut hvcc: Option<&[u8]> = None;
    let mut colr_full_range: Option<bool> = None;

    for child in BoxIter::new(children) {
        let (ctype, cpayload) = child?;
        match &ctype {
            b"avcC" => avcc = Some(cpayload),
            b"hvcC" => hvcc = Some(cpayload),
            b"fiel" => {
                // Byte 0: 1 = progressive, 2 = interlaced.
                if cpayload.first().copied() != Some(1) {
                    return None;
                }
            }
            b"colr" if cpayload.get(0..4) == Some(b"nclx") && cpayload.len() >= 11 => {
                colr_full_range = Some((cpayload[10] & 0x80) != 0);
            }
            _ => {}
        }
    }

    match entry_type {
        b"avc1" => {
            let info = parse_avcc(avcc?, colr_full_range)?;
            if info.width != stsd_width || info.height != stsd_height {
                return None;
            }
            Some(info)
        }
        b"hvc1" | b"hev1" => {
            let info = parse_hvcc(hvcc?, colr_full_range)?;
            if info.width != stsd_width || info.height != stsd_height {
                return None;
            }
            Some(info)
        }
        _ => None,
    }
}

fn map_yuv_pix_fmt(
    chroma_format_idc: u32,
    bit_depth: u32,
    full_range: bool,
) -> Option<&'static str> {
    match (chroma_format_idc, bit_depth, full_range) {
        (0, 8, _) => Some("gray"),
        (1, 8, false) => Some("yuv420p"),
        (1, 8, true) => Some("yuvj420p"),
        (2, 8, false) => Some("yuv422p"),
        (2, 8, true) => Some("yuvj422p"),
        (3, 8, false) => Some("yuv444p"),
        (3, 8, true) => Some("yuvj444p"),
        (1, 10, _) => Some("yuv420p10le"),
        (2, 10, _) => Some("yuv422p10le"),
        (3, 10, _) => Some("yuv444p10le"),
        _ => None,
    }
}

fn parse_avcc(avcc: &[u8], colr_full_range: Option<bool>) -> Option<VideoInfo> {
    if avcc.len() < 8 || avcc[0] != 1 {
        return None;
    }
    let num_sps = avcc[5] & 0x1f;
    if num_sps == 0 {
        return None;
    }
    let sps_len = usize::from(read_u16_be(avcc, 6)?);
    let sps_nal = avcc.get(8..8usize.checked_add(sps_len)?)?;
    if sps_nal.len() < 4 || (sps_nal[0] & 0x1f) != 7 {
        return None;
    }
    let rbsp = rbsp_from_nal(&sps_nal[1..])?;
    parse_h264_sps(&rbsp, colr_full_range)
}

fn skip_h264_scaling_list(br: &mut BitReader<'_>, size: usize) -> Option<()> {
    let mut last_scale = 8i32;
    let mut next_scale = 8i32;
    for _ in 0..size {
        if next_scale != 0 {
            let delta = br.read_se()?;
            next_scale = (last_scale + delta + 256) % 256;
        }
        if next_scale != 0 {
            last_scale = next_scale;
        }
    }
    Some(())
}

fn parse_h264_sps(rbsp: &[u8], colr_full_range: Option<bool>) -> Option<VideoInfo> {
    let mut br = BitReader::new(rbsp);
    let profile_idc = br.read_bits(8)?;
    let constraint_flags = br.read_bits(8)?;
    let _level_idc = br.read_bits(8)?;
    let _sps_id = br.read_ue()?;

    let profile = match profile_idc {
        66 => {
            if (constraint_flags & 0x40) != 0 {
                "Constrained Baseline"
            } else {
                "Baseline"
            }
        }
        77 => "Main",
        88 => "Extended",
        100 => {
            if (constraint_flags & 0x0c) == 0x0c {
                "Constrained High"
            } else {
                "High"
            }
        }
        110 => {
            if (constraint_flags & 0x10) != 0 {
                "High 10 Intra"
            } else {
                "High 10"
            }
        }
        122 => {
            if (constraint_flags & 0x10) != 0 {
                "High 4:2:2 Intra"
            } else {
                "High 4:2:2"
            }
        }
        244 => {
            if (constraint_flags & 0x10) != 0 {
                "High 4:4:4 Intra"
            } else {
                "High 4:4:4 Predictive"
            }
        }
        44 => "CAVLC 4:4:4",
        _ => return None,
    };

    let mut chroma_format_idc = 1u32;
    let mut bit_depth_luma = 8u32;
    let mut bit_depth_chroma = 8u32;

    if matches!(
        profile_idc,
        100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135
    ) {
        chroma_format_idc = br.read_ue()?;
        if chroma_format_idc > 3 {
            return None;
        }
        if chroma_format_idc == 3 && br.read_bit()? != 0 {
            // separate_colour_plane_flag
            return None;
        }
        bit_depth_luma = br.read_ue()?.checked_add(8)?;
        bit_depth_chroma = br.read_ue()?.checked_add(8)?;
        let _qpprime_y_zero_transform_bypass = br.read_bit()?;
        let seq_scaling_matrix_present = br.read_bit()?;
        if seq_scaling_matrix_present == 1 {
            let count = if chroma_format_idc != 3 { 8 } else { 12 };
            for i in 0..count {
                if br.read_bit()? == 1 {
                    skip_h264_scaling_list(&mut br, if i < 6 { 16 } else { 64 })?;
                }
            }
        }
    }

    if bit_depth_luma != bit_depth_chroma {
        return None;
    }

    let _log2_max_frame_num_minus4 = br.read_ue()?;
    let pic_order_cnt_type = br.read_ue()?;
    match pic_order_cnt_type {
        0 => {
            let _ = br.read_ue()?;
        }
        1 => {
            let _ = br.read_bit()?;
            let _ = br.read_se()?;
            let _ = br.read_se()?;
            let num_ref_frames_in_cycle = br.read_ue()?;
            if num_ref_frames_in_cycle > 255 {
                return None;
            }
            for _ in 0..num_ref_frames_in_cycle {
                let _ = br.read_se()?;
            }
        }
        2 => {}
        _ => return None,
    }
    let _max_num_ref_frames = br.read_ue()?;
    let _gaps_in_frame_num = br.read_bit()?;
    let pic_width_in_mbs_minus1 = br.read_ue()?;
    let pic_height_in_map_units_minus1 = br.read_ue()?;
    let frame_mbs_only_flag = br.read_bit()?;
    if frame_mbs_only_flag != 1 {
        // Potentially interlaced (MBAFF / PAFF): defer to ffprobe for exact field_order.
        return None;
    }
    let _direct_8x8_inference_flag = br.read_bit()?;
    let frame_cropping_flag = br.read_bit()?;
    let (crop_left, crop_right, crop_top, crop_bottom) = if frame_cropping_flag == 1 {
        (br.read_ue()?, br.read_ue()?, br.read_ue()?, br.read_ue()?)
    } else {
        (0, 0, 0, 0)
    };

    let (crop_unit_x, crop_unit_y) = match chroma_format_idc {
        0 => (1u32, 1u32),
        1 => (2u32, 2u32),
        2 => (2u32, 1u32),
        3 => (1u32, 1u32),
        _ => return None,
    };

    let coded_w = pic_width_in_mbs_minus1.checked_add(1)?.checked_mul(16)?;
    let coded_h = pic_height_in_map_units_minus1
        .checked_add(1)?
        .checked_mul(16)?;
    let crop_x = crop_left
        .checked_add(crop_right)?
        .checked_mul(crop_unit_x)?;
    let crop_y = crop_top
        .checked_add(crop_bottom)?
        .checked_mul(crop_unit_y)?;
    let width = i32::try_from(coded_w.checked_sub(crop_x)?).ok()?;
    let height = i32::try_from(coded_h.checked_sub(crop_y)?).ok()?;
    if width <= 0 || height <= 0 {
        return None;
    }

    let mut sps_full_range: Option<bool> = None;
    let mut matrix_coefficients: Option<u32> = None;
    if br.remaining_bits() >= 1 && br.read_bit()? == 1 {
        // VUI parameters
        if br.read_bit()? == 1 {
            let aspect_ratio_idc = br.read_bits(8)?;
            if aspect_ratio_idc == 255 {
                br.skip_bits(32)?;
            }
        }
        if br.read_bit()? == 1 {
            br.skip_bits(1)?;
        }
        if br.read_bit()? == 1 {
            let _video_format = br.read_bits(3)?;
            sps_full_range = Some(br.read_bit()? == 1);
            if br.read_bit()? == 1 {
                let _colour_primaries = br.read_bits(8)?;
                let _transfer = br.read_bits(8)?;
                matrix_coefficients = Some(br.read_bits(8)?);
            }
        }
    }

    if chroma_format_idc == 3 && matrix_coefficients == Some(0) {
        // Identity matrix -> RGB (gbrp) in FFmpeg.
        return None;
    }

    let full_range = match (sps_full_range, colr_full_range) {
        (Some(a), Some(b)) if a != b => return None,
        (Some(a), _) => a,
        (None, Some(b)) => b,
        (None, None) => false,
    };

    let pix_fmt = map_yuv_pix_fmt(chroma_format_idc, bit_depth_luma, full_range)?;
    Some(VideoInfo {
        codec: "h264",
        width,
        height,
        pix_fmt,
        profile,
        bit_depth: i32::try_from(bit_depth_luma).ok(),
    })
}

fn parse_hvcc(hvcc: &[u8], colr_full_range: Option<bool>) -> Option<VideoInfo> {
    if hvcc.len() < 23 || hvcc[0] != 1 {
        return None;
    }
    let profile_space = (hvcc[1] >> 6) & 0x03;
    let profile_idc = hvcc[1] & 0x1f;
    if profile_space != 0 {
        return None;
    }
    let profile = match profile_idc {
        1 => "Main",
        2 => "Main 10",
        3 => "Main Still Picture",
        _ => return None,
    };
    let progressive_source = (hvcc[6] & 0x80) != 0;
    let interlaced_source = (hvcc[6] & 0x40) != 0;
    if !progressive_source || interlaced_source {
        return None;
    }

    let num_arrays = usize::from(hvcc[22]);
    let mut off = 23usize;
    let mut sps_nal: Option<&[u8]> = None;

    for _ in 0..num_arrays {
        let array_header = *hvcc.get(off)?;
        let nal_type = array_header & 0x3f;
        let num_nalus = usize::from(read_u16_be(hvcc, off + 1)?);
        off = off.checked_add(3)?;
        for _ in 0..num_nalus {
            let nal_len = usize::from(read_u16_be(hvcc, off)?);
            off = off.checked_add(2)?;
            let nal = hvcc.get(off..off.checked_add(nal_len)?)?;
            off = off.checked_add(nal_len)?;
            if nal_type == 33 && sps_nal.is_none() {
                sps_nal = Some(nal);
            }
        }
    }

    let sps_nal = sps_nal?;
    if sps_nal.len() < 4 {
        return None;
    }
    let rbsp = rbsp_from_nal(&sps_nal[2..])?;
    parse_hevc_sps(&rbsp, profile, colr_full_range)
}

fn skip_hevc_profile_tier_level(br: &mut BitReader<'_>, max_sub_layers_minus1: u32) -> Option<()> {
    // general_profile_space(2) + general_tier_flag(1) + general_profile_idc(5)
    // + general_profile_compatibility_flag[32] + general_constraint_indicator_flags(48)
    // + general_level_idc(8) = 96 bits
    br.skip_bits(96)?;
    let n = usize::try_from(max_sub_layers_minus1).ok()?;
    if n > 7 {
        return None;
    }
    let mut sub_profile = [false; 7];
    let mut sub_level = [false; 7];
    for i in 0..n {
        sub_profile[i] = br.read_bit()? == 1;
        sub_level[i] = br.read_bit()? == 1;
    }
    if n > 0 {
        br.skip_bits((8 - n) * 2)?;
    }
    for i in 0..n {
        if sub_profile[i] {
            br.skip_bits(88)?;
        }
        if sub_level[i] {
            br.skip_bits(8)?;
        }
    }
    Some(())
}

fn parse_hevc_sps(
    rbsp: &[u8],
    profile: &'static str,
    colr_full_range: Option<bool>,
) -> Option<VideoInfo> {
    let mut br = BitReader::new(rbsp);
    let _vps_id = br.read_bits(4)?;
    let max_sub_layers_minus1 = br.read_bits(3)?;
    let _temporal_id_nesting = br.read_bit()?;

    skip_hevc_profile_tier_level(&mut br, max_sub_layers_minus1)?;

    let _sps_id = br.read_ue()?;
    let chroma_format_idc = br.read_ue()?;
    if chroma_format_idc > 3 {
        return None;
    }
    if chroma_format_idc == 3 && br.read_bit()? != 0 {
        return None;
    }
    let pic_w = br.read_ue()?;
    let pic_h = br.read_ue()?;
    let (crop_l, crop_r, crop_t, crop_b) = if br.read_bit()? == 1 {
        (br.read_ue()?, br.read_ue()?, br.read_ue()?, br.read_ue()?)
    } else {
        (0, 0, 0, 0)
    };
    let (sub_w, sub_h) = match chroma_format_idc {
        0 | 3 => (1u32, 1u32),
        1 => (2u32, 2u32),
        2 => (2u32, 1u32),
        _ => return None,
    };
    let width =
        i32::try_from(pic_w.checked_sub(crop_l.checked_add(crop_r)?.checked_mul(sub_w)?)?).ok()?;
    let height =
        i32::try_from(pic_h.checked_sub(crop_t.checked_add(crop_b)?.checked_mul(sub_h)?)?).ok()?;
    if width <= 0 || height <= 0 {
        return None;
    }

    let bit_depth_luma = br.read_ue()?.checked_add(8)?;
    let bit_depth_chroma = br.read_ue()?.checked_add(8)?;
    if bit_depth_luma != bit_depth_chroma {
        return None;
    }
    let log2_max_poc_lsb_minus4 = br.read_ue()?;
    let sub_layer_ordering = br.read_bit()? == 1;
    let start = if sub_layer_ordering {
        0
    } else {
        max_sub_layers_minus1
    };
    for _ in start..=max_sub_layers_minus1 {
        let _ = br.read_ue()?;
        let _ = br.read_ue()?;
        let _ = br.read_ue()?;
    }
    for _ in 0..6 {
        let _ = br.read_ue()?;
    }
    let scaling_list_enabled = br.read_bit()? == 1;
    if scaling_list_enabled && br.read_bit()? == 1 {
        return None;
    }
    let _amp_enabled = br.read_bit()?;
    let _sao_enabled = br.read_bit()?;
    if br.read_bit()? == 1 {
        br.skip_bits(8)?;
        let _ = br.read_ue()?;
        let _ = br.read_ue()?;
        let _ = br.read_bit()?;
    }

    // Parse short-term reference picture sets (ITU-T H.265 7.3.7) to reach VUI cleanly.
    let num_st_rps = usize::try_from(br.read_ue()?).ok()?;
    if num_st_rps > 64 {
        return None;
    }
    let mut num_delta_pocs = [0u32; 65];
    for idx in 0..num_st_rps {
        let inter_pred = idx > 0 && br.read_bit()? == 1;
        if inter_pred {
            let _delta_rps_sign = br.read_bit()?;
            let _abs_delta_rps_minus1 = br.read_ue()?;
            let prev = num_delta_pocs[idx - 1];
            let mut count = 0u32;
            for _ in 0..=prev {
                let used = br.read_bit()? == 1;
                if used || br.read_bit()? == 1 {
                    count += 1;
                }
            }
            num_delta_pocs[idx] = count;
        } else {
            let num_neg = br.read_ue()?;
            let num_pos = br.read_ue()?;
            if num_neg > 64 || num_pos > 64 {
                return None;
            }
            for _ in 0..num_neg {
                let _ = br.read_ue()?;
                let _ = br.read_bit()?;
            }
            for _ in 0..num_pos {
                let _ = br.read_ue()?;
                let _ = br.read_bit()?;
            }
            num_delta_pocs[idx] = num_neg + num_pos;
        }
    }

    if br.read_bit()? == 1 {
        let num_lt = br.read_ue()?;
        if num_lt > 32 {
            return None;
        }
        let poc_bits = usize::try_from(log2_max_poc_lsb_minus4.checked_add(4)?).ok()?;
        for _ in 0..num_lt {
            br.skip_bits(poc_bits + 1)?;
        }
    }
    let _temporal_mvp = br.read_bit()?;
    let _strong_intra_smoothing = br.read_bit()?;

    let mut sps_full_range: Option<bool> = None;
    let mut matrix_coefficients: Option<u32> = None;
    if br.read_bit()? == 1 {
        // VUI parameters
        if br.read_bit()? == 1 {
            let aspect_ratio_idc = br.read_bits(8)?;
            if aspect_ratio_idc == 255 {
                br.skip_bits(32)?;
            }
        }
        if br.read_bit()? == 1 {
            br.skip_bits(1)?;
        }
        if br.read_bit()? == 1 {
            let _video_format = br.read_bits(3)?;
            sps_full_range = Some(br.read_bit()? == 1);
            if br.read_bit()? == 1 {
                let _primaries = br.read_bits(8)?;
                let _transfer = br.read_bits(8)?;
                matrix_coefficients = Some(br.read_bits(8)?);
            }
        }
        if br.read_bit()? == 1 {
            let _ = br.read_ue()?;
            let _ = br.read_ue()?;
        }
        let _neutral_chroma = br.read_bit()?;
        if br.read_bit()? == 1 {
            // field_seq_flag: interlaced
            return None;
        }
    }

    if chroma_format_idc == 3 && matrix_coefficients == Some(0) {
        return None;
    }

    let full_range = match (sps_full_range, colr_full_range) {
        (Some(a), Some(b)) if a != b => return None,
        (Some(a), _) => a,
        (None, Some(b)) => b,
        (None, None) => false,
    };

    let pix_fmt = map_yuv_pix_fmt(chroma_format_idc, bit_depth_luma, full_range)?;
    Some(VideoInfo {
        codec: "hevc",
        width,
        height,
        pix_fmt,
        profile,
        bit_depth: None,
    })
}

// ============================================================================
// Audio Sample Entries (AAC mp4a/esds)
// ============================================================================

struct AudioInfo {
    codec: &'static str,
    profile: &'static str,
    sample_rate: i32,
    channels: i32,
    channel_layout: &'static str,
}

fn parse_audio_sample_entry(entry_type: &[u8; 4], payload: &[u8]) -> Option<AudioInfo> {
    if entry_type != b"mp4a" || payload.len() < 28 {
        return None;
    }
    let version = read_u16_be(payload, 8)?;
    if version != 0 {
        return None;
    }
    let children = &payload[28..];
    for child in BoxIter::new(children) {
        let (ctype, cpayload) = child?;
        if &ctype == b"esds" {
            return parse_esds(cpayload);
        }
    }
    None
}

fn read_mp4_descr_len(data: &[u8], pos: &mut usize) -> Option<usize> {
    let mut len = 0usize;
    for _ in 0..4 {
        let b = *data.get(*pos)?;
        *pos += 1;
        len = (len << 7) | usize::from(b & 0x7f);
        if (b & 0x80) == 0 {
            return Some(len);
        }
    }
    Some(len)
}

fn parse_esds(payload: &[u8]) -> Option<AudioInfo> {
    // FullBox: 4 bytes version/flags
    let data = payload.get(4..)?;
    let mut pos = 0usize;

    // ES_DescrTag (0x03)
    let tag = *data.get(pos)?;
    pos += 1;
    let es_end = if tag == 0x03 {
        let len = read_mp4_descr_len(data, &mut pos)?;
        let end = pos.checked_add(len)?.min(data.len());
        // Skip ES_ID (2 bytes)
        pos = pos.checked_add(2)?;
        let flags = *data.get(pos)?;
        pos += 1;
        if (flags & 0x80) != 0 {
            pos = pos.checked_add(2)?;
        }
        if (flags & 0x40) != 0 {
            let url_len = usize::from(*data.get(pos)?);
            pos = pos.checked_add(1)?.checked_add(url_len)?;
        }
        if (flags & 0x20) != 0 {
            pos = pos.checked_add(2)?;
        }
        end
    } else {
        return None;
    };

    // DecoderConfigDescrTag (0x04)
    if pos >= es_end || *data.get(pos)? != 0x04 {
        return None;
    }
    pos += 1;
    let dcd_len = read_mp4_descr_len(data, &mut pos)?;
    let dcd_end = pos.checked_add(dcd_len)?.min(es_end);
    if pos.checked_add(13)? > dcd_end {
        return None;
    }
    let object_type_indication = data[pos];
    if object_type_indication != 0x40 {
        // Only MPEG-4 Audio (AAC); MP3/MPEG-2 etc. fall back to ffprobe.
        return None;
    }
    pos += 13;

    // DecSpecificInfoTag (0x05)
    if pos >= dcd_end || *data.get(pos)? != 0x05 {
        return None;
    }
    pos += 1;
    let asc_len = read_mp4_descr_len(data, &mut pos)?;
    let asc = data.get(pos..pos.checked_add(asc_len)?)?;
    parse_aac_asc(asc)
}

fn parse_aac_asc(asc: &[u8]) -> Option<AudioInfo> {
    const SAMPLE_RATES: [i32; 13] = [
        96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000, 7350,
    ];
    let mut br = BitReader::new(asc);
    let aot = br.read_bits(5)?;
    let profile = match aot {
        1 => "Main",
        2 => "LC",
        3 => "SSR",
        4 => "LTP",
        _ => return None,
    };
    let freq_idx = br.read_bits(4)? as usize;
    let sample_rate = if freq_idx == 15 {
        i32::try_from(br.read_bits(24)?).ok().filter(|&v| v > 0)?
    } else {
        *SAMPLE_RATES.get(freq_idx)?
    };
    let chan_cfg = br.read_bits(4)?;
    let (channels, channel_layout) = match chan_cfg {
        1 => (1, "mono"),
        2 => (2, "stereo"),
        3 => (3, "3.0"),
        4 => (4, "4.0"),
        5 => (5, "5.0"),
        6 => (6, "5.1"),
        7 => (8, "7.1"),
        _ => return None,
    };

    // GASpecificConfig: frameLengthFlag(1), dependsOnCoreCoder(1), extensionFlag(1)
    let _frame_length_flag = br.read_bit()?;
    if br.read_bit()? != 0 || br.read_bit()? != 0 {
        return None;
    }

    // Check optional explicit SBR/PS sync extension (FFmpeg emits 0x2b7 + aot=5 + sbr=0 for LC).
    if br.remaining_bits() >= 16 {
        let sync_ext = br.read_bits(11)?;
        if sync_ext == 0x2b7 {
            let ext_aot = br.read_bits(5)?;
            if ext_aot != 5 {
                return None;
            }
            if br.remaining_bits() >= 1 && br.read_bit()? != 0 {
                // sbrPresentFlag == 1 => HE-AAC / HE-AACv2, defer to ffprobe.
                return None;
            }
        } else if sync_ext != 0 {
            return None;
        }
    }

    Some(AudioInfo {
        codec: "aac",
        profile,
        sample_rate,
        channels,
        channel_layout,
    })
}

// ============================================================================
// FLAC Container & Vorbis Comments
// ============================================================================

fn probe_flac<R: Read + Seek>(reader: &mut R, read_music_tags: bool) -> Option<Probe> {
    let mut magic = [0u8; 4];
    reader.read_exact(&mut magic).ok()?;
    if &magic != b"fLaC" {
        return None;
    }

    let mut sample_rate = 0u32;
    let mut channels = 0u8;
    let mut bits_per_sample = 0u8;
    let mut total_samples = 0u64;
    let mut have_streaminfo = false;
    let mut tags = Map::new();

    for idx in 0..MAX_FLAC_BLOCKS {
        let mut hdr = [0u8; 4];
        reader.read_exact(&mut hdr).ok()?;
        let is_last = (hdr[0] & 0x80) != 0;
        let block_type = hdr[0] & 0x7f;
        let block_len = u32::from_be_bytes([0, hdr[1], hdr[2], hdr[3]]) as usize;

        if idx == 0 && (block_type != 0 || block_len != 34) {
            return None;
        }

        match block_type {
            0 => {
                if block_len != 34 || have_streaminfo {
                    return None;
                }
                let mut si = [0u8; 34];
                reader.read_exact(&mut si).ok()?;
                let packed = read_u64_be(&si, 10)?;
                sample_rate = ((packed >> 44) & 0x0f_ffff) as u32;
                channels = (((packed >> 41) & 0x07) + 1) as u8;
                bits_per_sample = (((packed >> 36) & 0x1f) + 1) as u8;
                total_samples = packed & 0x0f_ffff_ffff;
                if sample_rate == 0 || total_samples == 0 {
                    return None;
                }
                have_streaminfo = true;
            }
            4 => {
                if block_len > MAX_VORBIS_COMMENT_BYTES {
                    return None;
                }
                let mut buf = vec![0u8; block_len];
                reader.read_exact(&mut buf).ok()?;
                parse_vorbis_comment(&buf, read_music_tags, &mut tags)?;
            }
            6 => {
                // Embedded PICTURE block produces an EmbeddedImage stream in ffprobe.
                return None;
            }
            127 => return None,
            _ => {
                reader
                    .seek(SeekFrom::Current(i64::try_from(block_len).ok()?))
                    .ok()?;
            }
        }

        if is_last {
            break;
        }
    }

    if !have_streaminfo {
        return None;
    }

    // Verify the first audio frame sync code follows the metadata blocks.
    let mut sync = [0u8; 2];
    reader.read_exact(&mut sync).ok()?;
    if sync[0] != 0xff || (sync[1] & 0xfc) != 0xf8 {
        return None;
    }

    let channel_layout = match channels {
        1 => "mono",
        2 => "stereo",
        3 => "3.0",
        4 => "quad",
        5 => "5.0",
        6 => "5.1",
        7 => "6.1",
        8 => "7.1",
        _ => return None,
    };

    let duration_us = av_rescale_rnd(total_samples, 1_000_000, u64::from(sample_rate))?;
    let duration_ticks = duration_ticks_from_us(duration_us);

    let stream = build_stream_json(
        "Audio",
        0,
        "flac",
        None,
        false,
        None,
        None,
        None,
        None,
        None,
        Some(i32::from(bits_per_sample)),
        None,
        Some(i32::from(channels)),
        Some(channel_layout),
        Some(i32::try_from(sample_rate).ok()?),
    );

    let music = if read_music_tags {
        MusicTags::parse(&Value::Object(tags))
    } else {
        MusicTags::default()
    };

    Some(Probe {
        music,
        duration_ticks,
        streams: serde_json::to_string(&[stream]).ok()?,
    })
}

fn parse_vorbis_comment(
    buf: &[u8],
    read_music_tags: bool,
    tags: &mut Map<String, Value>,
) -> Option<()> {
    let vendor_len = read_u32_le(buf, 0)? as usize;
    let mut off = 4usize.checked_add(vendor_len)?;
    let count = read_u32_le(buf, off)? as usize;
    off = off.checked_add(4)?;
    if count > 4096 {
        return None;
    }
    for _ in 0..count {
        let len = read_u32_le(buf, off)? as usize;
        off = off.checked_add(4)?;
        let entry = buf.get(off..off.checked_add(len)?)?;
        off = off.checked_add(len)?;
        let text = std::str::from_utf8(entry).ok()?;
        let Some((key, value)) = text.split_once('=') else {
            continue;
        };
        if key.eq_ignore_ascii_case("WAVEFORMATEXTENSIBLE_CHANNEL_MASK") {
            return None;
        }
        if read_music_tags {
            let lower = key.to_ascii_lowercase();
            let relevant = matches!(
                lower.as_str(),
                "title"
                    | "artist"
                    | "album_artist"
                    | "albumartist"
                    | "album artist"
                    | "album"
                    | "genre"
                    | "track"
                    | "tracknumber"
                    | "disc"
                    | "discnumber"
                    | "date"
                    | "year"
            );
            if relevant {
                // Defer to ffprobe if duplicate Vorbis comment keys appear.
                if tags.contains_key(&lower) {
                    return None;
                }
                tags.insert(lower, Value::String(value.to_owned()));
            }
        }
    }
    Some(())
}

// ============================================================================
// Matroska / WebM (MKV / MKA / WEBM)
// ============================================================================

const EBML_ID_HEADER: u32 = 0x1A45_DFA3;
const EBML_ID_DOC_TYPE: u32 = 0x4282;
const EBML_ID_SEGMENT: u32 = 0x1853_8067;
const EBML_ID_SEEK_HEAD: u32 = 0x114D_9B74;
const EBML_ID_SEEK: u32 = 0x4DBB;
const EBML_ID_SEEK_ID: u32 = 0x53AB;
const EBML_ID_SEEK_POSITION: u32 = 0x53AC;
const EBML_ID_INFO: u32 = 0x1549_A966;
const EBML_ID_TIMESTAMP_SCALE: u32 = 0x002A_D7B1;
const EBML_ID_DURATION: u32 = 0x4489;
const EBML_ID_TITLE: u32 = 0x7BA9;
const EBML_ID_TRACKS: u32 = 0x1654_AE6B;
const EBML_ID_TRACK_ENTRY: u32 = 0xAE;
const EBML_ID_TRACK_TYPE: u32 = 0x83;
const EBML_ID_FLAG_ENABLED: u32 = 0xB9;
const EBML_ID_FLAG_DEFAULT: u32 = 0x88;
const EBML_ID_FLAG_FORCED: u32 = 0x55AA;
const EBML_ID_FLAG_HEARING_IMPAIRED: u32 = 0x55AB;
const EBML_ID_DEFAULT_DURATION: u32 = 0x0023_E383;
const EBML_ID_NAME: u32 = 0x536E;
const EBML_ID_LANGUAGE: u32 = 0x0022_B59C;
const EBML_ID_LANGUAGE_BCP47: u32 = 0x0022_B59D;
const EBML_ID_CODEC_ID: u32 = 0x86;
const EBML_ID_CODEC_PRIVATE: u32 = 0x63A2;
const EBML_ID_CONTENT_ENCODINGS: u32 = 0x6D80;
const EBML_ID_TRACK_OPERATION: u32 = 0xE2;
const EBML_ID_VIDEO: u32 = 0xE0;
const EBML_ID_FLAG_INTERLACED: u32 = 0x9A;
const EBML_ID_STEREO_MODE: u32 = 0x53B8;
const EBML_ID_PIXEL_WIDTH: u32 = 0xB0;
const EBML_ID_PIXEL_HEIGHT: u32 = 0xBA;
const EBML_ID_PIXEL_CROP_BOTTOM: u32 = 0x54AA;
const EBML_ID_PIXEL_CROP_TOP: u32 = 0x54BB;
const EBML_ID_PIXEL_CROP_LEFT: u32 = 0x54CC;
const EBML_ID_PIXEL_CROP_RIGHT: u32 = 0x54DD;
const EBML_ID_COLOUR: u32 = 0x55B0;
const EBML_ID_COLOUR_RANGE: u32 = 0x55B9;
const EBML_ID_AUDIO: u32 = 0xE1;
const EBML_ID_SAMPLING_FREQ: u32 = 0xB5;
const EBML_ID_OUTPUT_SAMPLING_FREQ: u32 = 0x78B5;
const EBML_ID_CHANNELS: u32 = 0x9F;
const EBML_ID_CLUSTER: u32 = 0x1F43_B675;
const EBML_ID_ATTACHMENTS: u32 = 0x1941_A469;
const EBML_ID_TAGS: u32 = 0x1254_C367;
const EBML_ID_TAG: u32 = 0x7373;
const EBML_ID_TARGETS: u32 = 0x63C0;
const EBML_ID_TARGET_TRACK_UID: u32 = 0x63C5;
const EBML_ID_SIMPLE_TAG: u32 = 0x67C8;
const EBML_ID_TAG_NAME: u32 = 0x45A3;
const EBML_ID_VOID: u32 = 0xEC;

fn read_ebml_id(buf: &[u8], pos: usize) -> Option<(u32, usize)> {
    let first = *buf.get(pos)?;
    if first == 0 {
        return None;
    }
    let len = first.leading_zeros() as usize + 1;
    if len > 4 || pos.checked_add(len)? > buf.len() {
        return None;
    }
    let mut val = u32::from(first);
    for i in 1..len {
        val = (val << 8) | u32::from(buf[pos + i]);
    }
    Some((val, pos + len))
}

fn read_ebml_size(buf: &[u8], pos: usize) -> Option<(Option<u64>, usize)> {
    let first = *buf.get(pos)?;
    if first == 0 {
        return None;
    }
    let len = first.leading_zeros() as usize + 1;
    if len > 8 || pos.checked_add(len)? > buf.len() {
        return None;
    }
    let mask = 0xFFu8.checked_shr(len as u32).unwrap_or(0);
    let mut val = u64::from(first & mask);
    for i in 1..len {
        val = (val << 8) | u64::from(buf[pos + i]);
    }
    let unknown_sentinel = (1u64 << (7 * len)) - 1;
    if val == unknown_sentinel {
        Some((None, pos + len))
    } else {
        Some((Some(val), pos + len))
    }
}

fn read_ebml_uint(data: &[u8]) -> Option<u64> {
    if data.len() > 8 {
        return None;
    }
    let mut val = 0u64;
    for &b in data {
        val = (val << 8) | u64::from(b);
    }
    Some(val)
}

fn read_ebml_float(data: &[u8]) -> Option<f64> {
    match data.len() {
        0 => Some(0.0),
        4 => {
            let bytes: [u8; 4] = data.try_into().ok()?;
            Some(f64::from(f32::from_be_bytes(bytes)))
        }
        8 => {
            let bytes: [u8; 8] = data.try_into().ok()?;
            Some(f64::from_be_bytes(bytes))
        }
        _ => None,
    }
}

fn read_ebml_str(data: &[u8]) -> Option<&str> {
    let trimmed = match data.iter().rposition(|&b| b != 0) {
        Some(idx) => &data[..=idx],
        None => &[],
    };
    std::str::from_utf8(trimmed).ok()
}

struct EbmlIter<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> EbmlIter<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }
}

impl<'a> Iterator for EbmlIter<'a> {
    type Item = Option<(u32, &'a [u8])>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.pos == self.data.len() {
            return None;
        }
        let Some((id, after_id)) = read_ebml_id(self.data, self.pos) else {
            self.pos = self.data.len();
            return Some(None);
        };
        let Some((Some(size), payload_start)) = read_ebml_size(self.data, after_id) else {
            self.pos = self.data.len();
            return Some(None);
        };
        let Ok(size) = usize::try_from(size) else {
            self.pos = self.data.len();
            return Some(None);
        };
        let Some(end) = payload_start.checked_add(size) else {
            self.pos = self.data.len();
            return Some(None);
        };
        if end > self.data.len() {
            self.pos = self.data.len();
            return Some(None);
        }
        self.pos = end;
        Some(Some((id, &self.data[payload_start..end])))
    }
}

fn mkv_read_header<R: Read + Seek>(
    head: &[u8],
    reader: &mut R,
    offset: u64,
) -> Option<(u32, Option<u64>, u64)> {
    let mut hdr_buf = [0u8; 12];
    let n = if let Ok(off) = usize::try_from(offset)
        && off < head.len()
    {
        let avail = head.len() - off;
        if avail >= 12 || head.len() < MKV_INITIAL_READ {
            let take = avail.min(12);
            hdr_buf[..take].copy_from_slice(&head[off..off + take]);
            take
        } else {
            reader.seek(SeekFrom::Start(offset)).ok()?;
            read_exact_or_eof(reader, &mut hdr_buf)?
        }
    } else {
        reader.seek(SeekFrom::Start(offset)).ok()?;
        read_exact_or_eof(reader, &mut hdr_buf)?
    };
    if n == 0 {
        return None;
    }
    let slice = &hdr_buf[..n];
    let (id, after_id) = read_ebml_id(slice, 0)?;
    let (size, after_size) = read_ebml_size(slice, after_id)?;
    let payload_off = offset.checked_add(after_size as u64)?;
    Some((id, size, payload_off))
}

fn mkv_read_slice<'a, R: Read + Seek>(
    head: &'a [u8],
    reader: &mut R,
    offset: u64,
    len: usize,
) -> Option<Cow<'a, [u8]>> {
    if let Ok(off) = usize::try_from(offset)
        && let Some(end) = off.checked_add(len)
        && end <= head.len()
    {
        return Some(Cow::Borrowed(&head[off..end]));
    }
    reader.seek(SeekFrom::Start(offset)).ok()?;
    let mut buf = vec![0u8; len];
    reader.read_exact(&mut buf).ok()?;
    Some(Cow::Owned(buf))
}

fn mkv_read_element<'a, R: Read + Seek>(
    head: &'a [u8],
    reader: &mut R,
    offset: u64,
    expected_id: u32,
    max_len: usize,
) -> Option<Cow<'a, [u8]>> {
    let (id, size, payload_off) = mkv_read_header(head, reader, offset)?;
    if id != expected_id {
        return None;
    }
    let len = usize::try_from(size?).ok()?;
    if len > max_len {
        return None;
    }
    mkv_read_slice(head, reader, payload_off, len)
}

#[derive(Default)]
struct MkvSeekIndex {
    info_pos: Option<u64>,
    tracks_pos: Option<u64>,
    tags_positions: Vec<u64>,
    seek_head_positions: Vec<u64>,
}

fn parse_mkv_seek_head(
    data: &[u8],
    segment_data_start: u64,
    index: &mut MkvSeekIndex,
) -> Option<()> {
    let mut count = 0usize;
    for item in EbmlIter::new(data) {
        let (id, payload) = item?;
        if id != EBML_ID_SEEK {
            continue;
        }
        count += 1;
        if count > MAX_MKV_SEEK_ENTRIES {
            return None;
        }
        let mut seek_id: Option<u32> = None;
        let mut seek_pos: Option<u64> = None;
        for child in EbmlIter::new(payload) {
            let (cid, cdata) = child?;
            match cid {
                EBML_ID_SEEK_ID => {
                    if cdata.is_empty() || cdata.len() > 4 {
                        return None;
                    }
                    let mut v = 0u32;
                    for &b in cdata {
                        v = (v << 8) | u32::from(b);
                    }
                    seek_id = Some(v);
                }
                EBML_ID_SEEK_POSITION => {
                    seek_pos = Some(read_ebml_uint(cdata)?);
                }
                _ => {}
            }
        }
        let (Some(sid), Some(rel_pos)) = (seek_id, seek_pos) else {
            continue;
        };
        let abs_pos = segment_data_start.checked_add(rel_pos)?;
        match sid {
            EBML_ID_ATTACHMENTS => return None,
            EBML_ID_INFO => {
                if index.info_pos.is_none() {
                    index.info_pos = Some(abs_pos);
                }
            }
            EBML_ID_TRACKS => {
                if index.tracks_pos.is_none() {
                    index.tracks_pos = Some(abs_pos);
                }
            }
            EBML_ID_TAGS => {
                if !index.tags_positions.contains(&abs_pos) && index.tags_positions.len() < 8 {
                    index.tags_positions.push(abs_pos);
                }
            }
            EBML_ID_SEEK_HEAD
                if !index.seek_head_positions.contains(&abs_pos)
                    && index.seek_head_positions.len() < MAX_MKV_SEEK_HEADS =>
            {
                index.seek_head_positions.push(abs_pos);
            }
            _ => {}
        }
    }
    Some(())
}

fn check_mkv_simple_tags(data: &[u8], depth: usize) -> Option<bool> {
    if depth > 4 {
        return None;
    }
    for item in EbmlIter::new(data) {
        let (id, payload) = item?;
        if id != EBML_ID_SIMPLE_TAG {
            continue;
        }
        for child in EbmlIter::new(payload) {
            let (cid, cdata) = child?;
            match cid {
                EBML_ID_TAG_NAME => {
                    let name = read_ebml_str(cdata)?;
                    if name.eq_ignore_ascii_case("title") || name.eq_ignore_ascii_case("language") {
                        return Some(true);
                    }
                }
                EBML_ID_SIMPLE_TAG if check_mkv_simple_tags(cdata, depth + 1)? => {
                    return Some(true);
                }
                _ => {}
            }
        }
    }
    Some(false)
}

/// Returns `Some(true)` if any track-targeted tag sets `title` or `language` (must fall back).
fn mkv_tags_affect_tracks(data: &[u8]) -> Option<bool> {
    for item in EbmlIter::new(data) {
        let (id, payload) = item?;
        if id != EBML_ID_TAG {
            continue;
        }
        let mut targets_track = false;
        for child in EbmlIter::new(payload) {
            let (cid, cdata) = child?;
            if cid == EBML_ID_TARGETS {
                for target in EbmlIter::new(cdata) {
                    let (tid, _) = target?;
                    if tid == EBML_ID_TARGET_TRACK_UID {
                        targets_track = true;
                    }
                }
            }
        }
        if targets_track && check_mkv_simple_tags(payload, 0)? {
            return Some(true);
        }
    }
    Some(false)
}

fn parse_mkv_info(data: &[u8], read_music_tags: bool) -> Option<i64> {
    let mut timestamp_scale = 1_000_000u64;
    let mut duration: Option<f64> = None;

    for item in EbmlIter::new(data) {
        let (id, payload) = item?;
        match id {
            EBML_ID_TIMESTAMP_SCALE => {
                timestamp_scale = read_ebml_uint(payload)?;
                if timestamp_scale == 0 {
                    return None;
                }
            }
            EBML_ID_DURATION => {
                duration = Some(read_ebml_float(payload)?);
            }
            EBML_ID_TITLE if read_music_tags && !read_ebml_str(payload)?.trim().is_empty() => {
                return None;
            }
            _ => {}
        }
    }

    let duration = duration?;
    if !duration.is_finite() || duration <= 0.0 {
        return None;
    }
    // Matches FFmpeg matroskadec.c: duration_us = (int64_t)(duration * time_scale / 1000.0).
    let dur_us_f = duration * (timestamp_scale as f64) / 1000.0;
    if !dur_us_f.is_finite() || dur_us_f <= 0.0 || dur_us_f >= (i64::MAX / 10) as f64 {
        return None;
    }
    duration_ticks_from_us(dur_us_f as u64)
}

fn vorbis_channel_layout(channels: u8) -> Option<&'static str> {
    match channels {
        1 => Some("mono"),
        2 => Some("stereo"),
        3 => Some("3.0"),
        4 => Some("quad"),
        5 => Some("5.0"),
        6 => Some("5.1"),
        7 => Some("6.1"),
        8 => Some("7.1"),
        _ => None,
    }
}

fn parse_opus_head(cp: &[u8]) -> Option<(i32, &'static str)> {
    if cp.len() < 19 || &cp[0..8] != b"OpusHead" {
        return None;
    }
    let version = cp[8];
    if (version & 0xf0) != 0 {
        return None;
    }
    let channels = cp[9];
    let mapping_family = cp[18];
    let layout = match mapping_family {
        0 => match channels {
            1 => "mono",
            2 => "stereo",
            _ => return None,
        },
        1 => vorbis_channel_layout(channels)?,
        _ => return None,
    };
    Some((i32::from(channels), layout))
}

fn parse_flac_codec_private(cp: &[u8]) -> Option<(i32, i32, &'static str, i32)> {
    if cp.len() < 42 || &cp[0..4] != b"fLaC" {
        return None;
    }
    let mut off = 4usize;
    let mut sample_rate = 0u32;
    let mut channels = 0u8;
    let mut bits_per_sample = 0u8;
    let mut have_streaminfo = false;
    let mut dummy_tags = Map::new();

    for idx in 0..MAX_FLAC_BLOCKS {
        if off + 4 > cp.len() {
            return None;
        }
        let is_last = (cp[off] & 0x80) != 0;
        let block_type = cp[off] & 0x7f;
        let block_len = u32::from_be_bytes([0, cp[off + 1], cp[off + 2], cp[off + 3]]) as usize;
        off += 4;
        let block = cp.get(off..off.checked_add(block_len)?)?;
        off += block_len;

        if idx == 0 && (block_type != 0 || block_len != 34) {
            return None;
        }

        match block_type {
            0 => {
                if block_len != 34 || have_streaminfo {
                    return None;
                }
                let packed = read_u64_be(block, 10)?;
                sample_rate = ((packed >> 44) & 0x0f_ffff) as u32;
                channels = (((packed >> 41) & 0x07) + 1) as u8;
                bits_per_sample = (((packed >> 36) & 0x1f) + 1) as u8;
                if sample_rate == 0 {
                    return None;
                }
                have_streaminfo = true;
            }
            4 => {
                // Reject WAVEFORMATEXTENSIBLE_CHANNEL_MASK just like standalone FLAC.
                parse_vorbis_comment(block, false, &mut dummy_tags)?;
            }
            6 | 127 => return None,
            _ => {}
        }

        if is_last {
            break;
        }
    }

    if !have_streaminfo {
        return None;
    }
    let layout = vorbis_channel_layout(channels)?;
    Some((
        i32::try_from(sample_rate).ok()?,
        i32::from(channels),
        layout,
        i32::from(bits_per_sample),
    ))
}

fn parse_mkv_track_entry(data: &[u8], index: i64) -> Option<Value> {
    let mut track_type: Option<u64> = None;
    let mut flag_enabled = true;
    let mut flag_default = true; // Matroska spec default is 1 when omitted.
    let mut flag_forced = false;
    let mut flag_hearing_impaired = false;
    let mut default_duration: Option<u64> = None;
    let mut language: Option<&str> = Some("eng"); // Matroska spec default is "eng" when omitted.
    let mut name: Option<&str> = None;
    let mut codec_id: Option<&str> = None;
    let mut codec_private: Option<&[u8]> = None;

    let mut pixel_width: Option<u64> = None;
    let mut pixel_height: Option<u64> = None;
    let mut colour_full_range: Option<bool> = None;

    let mut audio_channels: Option<u64> = None;
    let mut audio_sampling_freq: Option<f64> = None;
    let mut audio_output_sampling_freq: Option<f64> = None;

    for item in EbmlIter::new(data) {
        let (id, payload) = item?;
        match id {
            EBML_ID_TRACK_TYPE => track_type = Some(read_ebml_uint(payload)?),
            EBML_ID_FLAG_ENABLED => flag_enabled = read_ebml_uint(payload)? != 0,
            EBML_ID_FLAG_DEFAULT => flag_default = read_ebml_uint(payload)? != 0,
            EBML_ID_FLAG_FORCED => flag_forced = read_ebml_uint(payload)? != 0,
            EBML_ID_FLAG_HEARING_IMPAIRED => flag_hearing_impaired = read_ebml_uint(payload)? != 0,
            EBML_ID_DEFAULT_DURATION => default_duration = Some(read_ebml_uint(payload)?),
            EBML_ID_LANGUAGE => {
                let s = read_ebml_str(payload)?;
                language = if s.is_empty() || s == "und" {
                    None
                } else {
                    Some(s)
                };
            }
            EBML_ID_LANGUAGE_BCP47 => return None,
            EBML_ID_NAME => {
                let s = read_ebml_str(payload)?;
                if !s.is_empty() {
                    name = Some(s);
                }
            }
            EBML_ID_CODEC_ID => codec_id = Some(read_ebml_str(payload)?),
            EBML_ID_CODEC_PRIVATE => codec_private = Some(payload),
            EBML_ID_CONTENT_ENCODINGS | EBML_ID_TRACK_OPERATION => return None,
            EBML_ID_VIDEO => {
                for vitem in EbmlIter::new(payload) {
                    let (vid, vdata) = vitem?;
                    match vid {
                        EBML_ID_FLAG_INTERLACED => {
                            if read_ebml_uint(vdata)? == 1 {
                                return None;
                            }
                        }
                        EBML_ID_STEREO_MODE => {
                            if read_ebml_uint(vdata)? != 0 {
                                return None;
                            }
                        }
                        EBML_ID_PIXEL_WIDTH => pixel_width = Some(read_ebml_uint(vdata)?),
                        EBML_ID_PIXEL_HEIGHT => pixel_height = Some(read_ebml_uint(vdata)?),
                        EBML_ID_PIXEL_CROP_BOTTOM
                        | EBML_ID_PIXEL_CROP_TOP
                        | EBML_ID_PIXEL_CROP_LEFT
                        | EBML_ID_PIXEL_CROP_RIGHT => {
                            if read_ebml_uint(vdata)? != 0 {
                                return None;
                            }
                        }
                        EBML_ID_COLOUR => {
                            for citem in EbmlIter::new(vdata) {
                                let (cid, cdata) = citem?;
                                if cid == EBML_ID_COLOUR_RANGE {
                                    colour_full_range = match read_ebml_uint(cdata)? {
                                        0 => None,
                                        1 => Some(false),
                                        2 => Some(true),
                                        _ => return None,
                                    };
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
            EBML_ID_AUDIO => {
                for aitem in EbmlIter::new(payload) {
                    let (aid, adata) = aitem?;
                    match aid {
                        EBML_ID_CHANNELS => audio_channels = Some(read_ebml_uint(adata)?),
                        EBML_ID_SAMPLING_FREQ => {
                            audio_sampling_freq = Some(read_ebml_float(adata)?)
                        }
                        EBML_ID_OUTPUT_SAMPLING_FREQ => {
                            audio_output_sampling_freq = Some(read_ebml_float(adata)?)
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }

    if !flag_enabled {
        return None;
    }

    let codec_id = codec_id?;
    match track_type? {
        1 => {
            // Video
            let dd = default_duration.filter(|&v| v > 0)?;
            let (fps_num, fps_den) = av_reduce(1_000_000_000, dd, 30_000)?;
            let fps = (fps_num as f64) / (fps_den as f64);
            if !fps.is_finite() || fps <= 0.0 {
                return None;
            }
            let cp = codec_private?;
            let video = match codec_id {
                "V_MPEG4/ISO/AVC" => parse_avcc(cp, colour_full_range)?,
                "V_MPEGH/ISO/HEVC" => parse_hvcc(cp, colour_full_range)?,
                _ => return None,
            };
            if let Some(w) = pixel_width
                && w != 0
                && i32::try_from(w).ok() != Some(video.width)
            {
                return None;
            }
            if let Some(h) = pixel_height
                && h != 0
                && i32::try_from(h).ok() != Some(video.height)
            {
                return None;
            }
            Some(build_stream_json_full(
                "Video",
                index,
                video.codec,
                name,
                language,
                flag_default,
                flag_forced,
                flag_hearing_impaired,
                Some(video.width),
                Some(video.height),
                Some(video.pix_fmt),
                Some(video.profile),
                None,
                video.bit_depth,
                Some(fps),
                None,
                None,
                None,
            ))
        }
        2 => {
            // Audio
            match codec_id {
                "A_AAC" => {
                    let audio = parse_aac_asc(codec_private?)?;
                    if let Some(ch) = audio_channels
                        && ch != 0
                        && i32::try_from(ch).ok() != Some(audio.channels)
                    {
                        return None;
                    }
                    if let Some(out_sr) = audio_output_sampling_freq
                        && (out_sr - f64::from(audio.sample_rate)).abs() > 0.5
                    {
                        return None;
                    }
                    Some(build_stream_json_full(
                        "Audio",
                        index,
                        audio.codec,
                        name,
                        language,
                        flag_default,
                        flag_forced,
                        flag_hearing_impaired,
                        None,
                        None,
                        None,
                        Some(audio.profile),
                        None,
                        None,
                        None,
                        Some(audio.channels),
                        Some(audio.channel_layout),
                        Some(audio.sample_rate),
                    ))
                }
                "A_OPUS" => {
                    let (channels, layout) = parse_opus_head(codec_private?)?;
                    if let Some(ch) = audio_channels
                        && ch != 0
                        && i32::try_from(ch).ok() != Some(channels)
                    {
                        return None;
                    }
                    Some(build_stream_json_full(
                        "Audio",
                        index,
                        "opus",
                        name,
                        language,
                        flag_default,
                        flag_forced,
                        flag_hearing_impaired,
                        None,
                        None,
                        None,
                        None,
                        None,
                        None,
                        None,
                        Some(channels),
                        Some(layout),
                        Some(48000),
                    ))
                }
                "A_FLAC" => {
                    let (sample_rate, channels, layout, bit_depth) =
                        parse_flac_codec_private(codec_private?)?;
                    if let Some(ch) = audio_channels
                        && ch != 0
                        && i32::try_from(ch).ok() != Some(channels)
                    {
                        return None;
                    }
                    if let Some(sr) = audio_sampling_freq
                        && (sr - f64::from(sample_rate)).abs() > 0.5
                    {
                        return None;
                    }
                    Some(build_stream_json_full(
                        "Audio",
                        index,
                        "flac",
                        name,
                        language,
                        flag_default,
                        flag_forced,
                        flag_hearing_impaired,
                        None,
                        None,
                        None,
                        None,
                        None,
                        Some(bit_depth),
                        None,
                        Some(channels),
                        Some(layout),
                        Some(sample_rate),
                    ))
                }
                _ => None,
            }
        }
        17 => {
            // Subtitle
            let codec = match codec_id {
                "S_TEXT/UTF8" => "subrip",
                "S_TEXT/ASS" | "S_TEXT/SSA" | "S_ASS" | "S_SSA" => "ass",
                _ => return None,
            };
            Some(build_stream_json_full(
                "Subtitle",
                index,
                codec,
                name,
                language,
                flag_default,
                flag_forced,
                flag_hearing_impaired,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
            ))
        }
        _ => None,
    }
}

fn probe_matroska<R: Read + Seek>(reader: &mut R, read_music_tags: bool) -> Option<Probe> {
    // Fast-path single read: covers EBML header + SeekHead + Info + Tracks (+ inline Tags) on 99% of MKVs.
    let mut head = vec![0u8; MKV_INITIAL_READ];
    let n = read_exact_or_eof(reader, &mut head)?;
    head.truncate(n);
    if head.len() < 12 {
        return None;
    }

    // 1. Verify EBML header & DocType ("matroska" or "webm").
    let (ebml_id, ebml_size, ebml_payload_off) = mkv_read_header(&head, reader, 0)?;
    if ebml_id != EBML_ID_HEADER {
        return None;
    }
    let ebml_len = usize::try_from(ebml_size?).ok()?;
    if ebml_len > MAX_EBML_HEADER_BYTES {
        return None;
    }
    let ebml_data = mkv_read_slice(&head, reader, ebml_payload_off, ebml_len)?;
    let mut valid_doctype = false;
    for item in EbmlIter::new(&ebml_data) {
        let (id, payload) = item?;
        if id == EBML_ID_DOC_TYPE {
            let dt = read_ebml_str(payload)?;
            if dt == "matroska" || dt == "webm" {
                valid_doctype = true;
            }
        }
    }
    if !valid_doctype {
        return None;
    }

    // 2. Locate Segment (skip optional Void elements).
    let mut pos = ebml_payload_off.checked_add(ebml_len as u64)?;
    let (segment_data_start, segment_end) = {
        let mut found = None;
        for _ in 0..8 {
            let (id, size, payload_off) = mkv_read_header(&head, reader, pos)?;
            if id == EBML_ID_SEGMENT {
                let end = match size {
                    Some(sz) => Some(payload_off.checked_add(sz)?),
                    None => None,
                };
                found = Some((payload_off, end));
                break;
            }
            if id == EBML_ID_VOID {
                pos = payload_off.checked_add(size?)?;
            } else {
                return None;
            }
        }
        found?
    };

    // 3. Scan top-level Segment elements up to Cluster.
    let mut seek_index = MkvSeekIndex::default();
    let mut visited_seek_heads: Vec<u64> = Vec::new();
    let mut visited_tags: Vec<u64> = Vec::new();
    let mut info_data: Option<Cow<'_, [u8]>> = None;
    let mut tracks_data: Option<Cow<'_, [u8]>> = None;
    let mut has_tags = false;

    let mut cur = segment_data_start;
    for _ in 0..MAX_MKV_TOP_ELEMENTS {
        if let Some(end) = segment_end
            && cur >= end
        {
            break;
        }
        let Some((id, size, payload_off)) = mkv_read_header(&head, reader, cur) else {
            break;
        };
        match id {
            EBML_ID_ATTACHMENTS => return None,
            EBML_ID_CLUSTER => break,
            EBML_ID_SEEK_HEAD => {
                let len = usize::try_from(size?).ok()?;
                if len > MAX_MKV_SECTION_BYTES {
                    return None;
                }
                if !visited_seek_heads.contains(&cur) {
                    visited_seek_heads.push(cur);
                    let data = mkv_read_slice(&head, reader, payload_off, len)?;
                    parse_mkv_seek_head(&data, segment_data_start, &mut seek_index)?;
                }
                cur = payload_off.checked_add(len as u64)?;
            }
            EBML_ID_INFO => {
                let len = usize::try_from(size?).ok()?;
                if len > MAX_MKV_SECTION_BYTES {
                    return None;
                }
                if info_data.is_none() {
                    info_data = Some(mkv_read_slice(&head, reader, payload_off, len)?);
                }
                cur = payload_off.checked_add(len as u64)?;
            }
            EBML_ID_TRACKS => {
                let len = usize::try_from(size?).ok()?;
                if len > MAX_MKV_SECTION_BYTES {
                    return None;
                }
                if tracks_data.is_none() {
                    tracks_data = Some(mkv_read_slice(&head, reader, payload_off, len)?);
                }
                cur = payload_off.checked_add(len as u64)?;
            }
            EBML_ID_TAGS => {
                has_tags = true;
                if read_music_tags {
                    return None;
                }
                let len = usize::try_from(size?).ok()?;
                if len > MAX_MKV_SECTION_BYTES {
                    return None;
                }
                if !visited_tags.contains(&cur) {
                    visited_tags.push(cur);
                    let data = mkv_read_slice(&head, reader, payload_off, len)?;
                    if mkv_tags_affect_tracks(&data)? {
                        return None;
                    }
                }
                cur = payload_off.checked_add(len as u64)?;
            }
            _ => {
                let sz = size?;
                cur = payload_off.checked_add(sz)?;
            }
        }
    }

    // 4. Follow any chained SeekHead entries (e.g. mkvmerge secondary SeekHead at end of file).
    let mut sh_idx = 0usize;
    while sh_idx < seek_index.seek_head_positions.len() {
        let sh_pos = seek_index.seek_head_positions[sh_idx];
        sh_idx += 1;
        if visited_seek_heads.contains(&sh_pos) {
            continue;
        }
        if visited_seek_heads.len() >= MAX_MKV_SEEK_HEADS {
            return None;
        }
        visited_seek_heads.push(sh_pos);
        let data = mkv_read_element(
            &head,
            reader,
            sh_pos,
            EBML_ID_SEEK_HEAD,
            MAX_MKV_SECTION_BYTES,
        )?;
        parse_mkv_seek_head(&data, segment_data_start, &mut seek_index)?;
    }

    if !seek_index.tags_positions.is_empty() {
        has_tags = true;
    }
    if read_music_tags && has_tags {
        return None;
    }

    // Check any SeekHead-referenced Tags sections we haven't already inspected.
    for &tpos in &seek_index.tags_positions {
        if visited_tags.contains(&tpos) {
            continue;
        }
        visited_tags.push(tpos);
        let data = mkv_read_element(&head, reader, tpos, EBML_ID_TAGS, MAX_MKV_SECTION_BYTES)?;
        if mkv_tags_affect_tracks(&data)? {
            return None;
        }
    }

    // Load Info / Tracks via SeekHead if they appeared after Cluster.
    let info_data = match info_data {
        Some(d) => d,
        None => mkv_read_element(
            &head,
            reader,
            seek_index.info_pos?,
            EBML_ID_INFO,
            MAX_MKV_SECTION_BYTES,
        )?,
    };
    let tracks_data = match tracks_data {
        Some(d) => d,
        None => mkv_read_element(
            &head,
            reader,
            seek_index.tracks_pos?,
            EBML_ID_TRACKS,
            MAX_MKV_SECTION_BYTES,
        )?,
    };

    // 5. Parse Info & Tracks.
    let duration_ticks = parse_mkv_info(&info_data, read_music_tags)?;

    let mut streams = Vec::new();
    for item in EbmlIter::new(&tracks_data) {
        let (id, payload) = item?;
        if id != EBML_ID_TRACK_ENTRY {
            continue;
        }
        if streams.len() >= MAX_STREAMS {
            return None;
        }
        let stream = parse_mkv_track_entry(payload, streams.len() as i64)?;
        streams.push(stream);
    }
    if streams.is_empty() {
        return None;
    }

    Some(Probe {
        music: MusicTags::default(),
        duration_ticks: Some(duration_ticks),
        streams: serde_json::to_string(&streams).ok()?,
    })
}

// ============================================================================
// MP3 (MPEG-1/2/2.5 Layer III + ID3v2.3/2.4 + ID3v1 + Xing/Info)
// ============================================================================

const ID3V1_GENRES: [&str; 192] = [
    "Blues",
    "Classic Rock",
    "Country",
    "Dance",
    "Disco",
    "Funk",
    "Grunge",
    "Hip-Hop",
    "Jazz",
    "Metal",
    "New Age",
    "Oldies",
    "Other",
    "Pop",
    "R&B",
    "Rap",
    "Reggae",
    "Rock",
    "Techno",
    "Industrial",
    "Alternative",
    "Ska",
    "Death Metal",
    "Pranks",
    "Soundtrack",
    "Euro-Techno",
    "Ambient",
    "Trip-Hop",
    "Vocal",
    "Jazz+Funk",
    "Fusion",
    "Trance",
    "Classical",
    "Instrumental",
    "Acid",
    "House",
    "Game",
    "Sound Clip",
    "Gospel",
    "Noise",
    "AlternRock",
    "Bass",
    "Soul",
    "Punk",
    "Space",
    "Meditative",
    "Instrumental Pop",
    "Instrumental Rock",
    "Ethnic",
    "Gothic",
    "Darkwave",
    "Techno-Industrial",
    "Electronic",
    "Pop-Folk",
    "Eurodance",
    "Dream",
    "Southern Rock",
    "Comedy",
    "Cult",
    "Gangsta",
    "Top 40",
    "Christian Rap",
    "Pop/Funk",
    "Jungle",
    "Native American",
    "Cabaret",
    "New Wave",
    "Psychedelic",
    "Rave",
    "Showtunes",
    "Trailer",
    "Lo-Fi",
    "Tribal",
    "Acid Punk",
    "Acid Jazz",
    "Polka",
    "Retro",
    "Musical",
    "Rock & Roll",
    "Hard Rock",
    "Folk",
    "Folk-Rock",
    "National Folk",
    "Swing",
    "Fast Fusion",
    "Bebop",
    "Latin",
    "Revival",
    "Celtic",
    "Bluegrass",
    "Avantgarde",
    "Gothic Rock",
    "Progressive Rock",
    "Psychedelic Rock",
    "Symphonic Rock",
    "Slow Rock",
    "Big Band",
    "Chorus",
    "Easy Listening",
    "Acoustic",
    "Humour",
    "Speech",
    "Chanson",
    "Opera",
    "Chamber Music",
    "Sonata",
    "Symphony",
    "Booty Bass",
    "Primus",
    "Porn Groove",
    "Satire",
    "Slow Jam",
    "Club",
    "Tango",
    "Samba",
    "Folklore",
    "Ballad",
    "Power Ballad",
    "Rhythmic Soul",
    "Freestyle",
    "Duet",
    "Punk Rock",
    "Drum Solo",
    "A Cappella",
    "Euro-House",
    "Dance Hall",
    "Goa",
    "Drum & Bass",
    "Club-House",
    "Hardcore Techno",
    "Terror",
    "Indie",
    "BritPop",
    "Negerpunk",
    "Polsk Punk",
    "Beat",
    "Christian Gangsta Rap",
    "Heavy Metal",
    "Black Metal",
    "Crossover",
    "Contemporary Christian",
    "Christian Rock",
    "Merengue",
    "Salsa",
    "Thrash Metal",
    "Anime",
    "Jpop",
    "Synthpop",
    "Abstract",
    "Art Rock",
    "Baroque",
    "Bhangra",
    "Big Beat",
    "Breakbeat",
    "Chillout",
    "Downtempo",
    "Dub",
    "EBM",
    "Eclectic",
    "Electro",
    "Electroclash",
    "Emo",
    "Experimental",
    "Garage",
    "Global",
    "IDM",
    "Illbient",
    "Industro-Goth",
    "Jam Band",
    "Krautrock",
    "Leftfield",
    "Lounge",
    "Math Rock",
    "New Romantic",
    "Nu-Breakz",
    "Post-Punk",
    "Post-Rock",
    "Psytrance",
    "Shoegaze",
    "Space Rock",
    "Trop Rock",
    "World Music",
    "Neoclassical",
    "Audiobook",
    "Audio Theatre",
    "Neue Deutsche Welle",
    "Podcast",
    "Indie Rock",
    "G-Funk",
    "Dubstep",
    "Garage Rock",
    "Psybient",
];

fn read_syncsafe_u32(bytes: &[u8]) -> Option<u32> {
    if bytes.len() < 4 {
        return None;
    }
    if (bytes[0] | bytes[1] | bytes[2] | bytes[3]) & 0x80 != 0 {
        return None;
    }
    Some(
        (u32::from(bytes[0]) << 21)
            | (u32::from(bytes[1]) << 14)
            | (u32::from(bytes[2]) << 7)
            | u32::from(bytes[3]),
    )
}

fn decode_utf16_units(bytes: &[u8], little_endian: bool) -> Option<String> {
    if !bytes.len().is_multiple_of(2) {
        return None;
    }
    let mut units: Vec<u16> = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&[b0, b1]| {
            if little_endian {
                u16::from_le_bytes([b0, b1])
            } else {
                u16::from_be_bytes([b0, b1])
            }
        })
        .collect();
    while units.last() == Some(&0) {
        units.pop();
    }
    if units.contains(&0) {
        // Interior NUL (multi-value ID3v2.4 text frame): fall back to ffprobe.
        return None;
    }
    char::decode_utf16(units)
        .collect::<Result<String, _>>()
        .ok()
}

fn decode_id3v2_text(payload: &[u8]) -> Option<String> {
    let (&encoding, data) = payload.split_first()?;
    match encoding {
        0 => {
            // ISO-8859-1 (Latin-1)
            let trimmed = match data.iter().rposition(|&b| b != 0) {
                Some(idx) => &data[..=idx],
                None => &[],
            };
            if trimmed.contains(&0) {
                return None;
            }
            Some(trimmed.iter().map(|&b| char::from(b)).collect())
        }
        1 => {
            // UTF-16 with BOM
            if data.is_empty() {
                return Some(String::new());
            }
            if data.len() < 2 {
                return None;
            }
            match (data[0], data[1]) {
                (0xFF, 0xFE) => decode_utf16_units(&data[2..], true),
                (0xFE, 0xFF) => decode_utf16_units(&data[2..], false),
                _ => None,
            }
        }
        2 => {
            // UTF-16BE without BOM
            decode_utf16_units(data, false)
        }
        3 => {
            // UTF-8
            let trimmed = match data.iter().rposition(|&b| b != 0) {
                Some(idx) => &data[..=idx],
                None => &[],
            };
            if trimmed.contains(&0) {
                return None;
            }
            std::str::from_utf8(trimmed).ok().map(str::to_owned)
        }
        _ => None,
    }
}

fn resolve_id3v2_genre(raw: String) -> Option<String> {
    if let Some(rest) = raw.strip_prefix('(') {
        let close = rest.find(')')?;
        let num_str = &rest[..close];
        if !num_str.is_empty() && num_str.bytes().all(|b| b.is_ascii_digit()) {
            let idx: usize = num_str.parse().ok()?;
            let genre = *ID3V1_GENRES.get(idx)?;
            // Defer complex refinements like "(17)(18)" or "(RX)" to ffprobe.
            if close + 1 == rest.len() {
                return Some(genre.to_owned());
            }
            return None;
        }
        return None;
    }
    if !raw.is_empty() && raw.bytes().all(|b| b.is_ascii_digit()) {
        let idx: usize = raw.parse().ok()?;
        return ID3V1_GENRES.get(idx).map(|&g| g.to_owned());
    }
    Some(raw)
}

fn parse_id3v2_frames(
    body: &[u8],
    ver_major: u8,
    read_music_tags: bool,
    tags: &mut Map<String, Value>,
) -> Option<()> {
    let mut pos = 0usize;
    let mut frames = 0usize;

    while pos + 10 <= body.len() {
        let id = &body[pos..pos + 4];
        if id[0] == 0 {
            // Zero padding at end of ID3v2 tag.
            break;
        }
        if !id
            .iter()
            .all(|&b| b.is_ascii_uppercase() || b.is_ascii_digit())
        {
            return None;
        }
        frames += 1;
        if frames > MAX_ID3V2_FRAMES {
            return None;
        }
        let frame_size = if ver_major == 4 {
            read_syncsafe_u32(&body[pos + 4..pos + 8])? as usize
        } else {
            read_u32_be(body, pos + 4)? as usize
        };
        let format_flags = body[pos + 9];
        if format_flags != 0 {
            // Compression / encryption / unsync / data-length indicator: fall back.
            return None;
        }
        let payload_start = pos + 10;
        let payload_end = payload_start.checked_add(frame_size)?;
        let payload = body.get(payload_start..payload_end)?;
        pos = payload_end;

        if id == b"APIC" {
            // Embedded cover art produces an EmbeddedImage video stream in ffprobe.
            return None;
        }
        if !read_music_tags {
            continue;
        }
        if id == b"TXXX" {
            return None;
        }

        let key = match id {
            b"TIT2" => "title",
            b"TPE1" => "artist",
            b"TPE2" => "album_artist",
            b"TALB" => "album",
            b"TCON" => "genre",
            b"TDRC" | b"TYER" => "date",
            b"TRCK" => "track",
            b"TPOS" => "disc",
            _ => continue,
        };
        if tags.contains_key(key) {
            return None;
        }
        let text = decode_id3v2_text(payload)?;
        let text = if key == "genre" {
            resolve_id3v2_genre(text)?
        } else {
            text
        };
        if !text.is_empty() {
            tags.insert(key.to_owned(), Value::String(text));
        }
    }
    Some(())
}

fn decode_id3v1_field(raw: &[u8]) -> Option<String> {
    let end = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
    let s: String = raw[..end].iter().map(|&b| char::from(b)).collect();
    let trimmed = s.trim_end_matches(' ');
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn parse_id3v1_tags(tag: &[u8], tags: &mut Map<String, Value>) {
    if let Some(v) = decode_id3v1_field(&tag[3..33]) {
        tags.entry("title".to_owned()).or_insert(Value::String(v));
    }
    if let Some(v) = decode_id3v1_field(&tag[33..63]) {
        tags.entry("artist".to_owned()).or_insert(Value::String(v));
    }
    if let Some(v) = decode_id3v1_field(&tag[63..93]) {
        tags.entry("album".to_owned()).or_insert(Value::String(v));
    }
    if let Some(v) = decode_id3v1_field(&tag[93..97]) {
        tags.entry("date".to_owned()).or_insert(Value::String(v));
    }
    if tag[125] == 0 && tag[126] != 0 {
        tags.entry("track".to_owned())
            .or_insert(Value::String(tag[126].to_string()));
    }
    if let Some(&genre) = ID3V1_GENRES.get(usize::from(tag[127])) {
        tags.entry("genre".to_owned())
            .or_insert(Value::String(genre.to_owned()));
    }
}

#[derive(Clone, Copy)]
struct Mp3FrameHeader {
    version: u8,
    bitrate: i32,
    sample_rate: i32,
    samples_per_frame: u32,
    channels: i32,
    channel_layout: &'static str,
    frame_len: usize,
    side_info_len: usize,
}

fn parse_mp3_frame_header(bytes: &[u8]) -> Option<Mp3FrameHeader> {
    const BITRATES_V1_L3: [i32; 15] = [
        0, 32000, 40000, 48000, 56000, 64000, 80000, 96000, 112000, 128000, 160000, 192000, 224000,
        256000, 320000,
    ];
    const BITRATES_V2_L3: [i32; 15] = [
        0, 8000, 16000, 24000, 32000, 40000, 48000, 56000, 64000, 80000, 96000, 112000, 128000,
        144000, 160000,
    ];
    const SAMPLE_RATES_V1: [i32; 3] = [44100, 48000, 32000];
    const SAMPLE_RATES_V2: [i32; 3] = [22050, 24000, 16000];
    const SAMPLE_RATES_V25: [i32; 3] = [11025, 12000, 8000];

    let hdr = read_u32_be(bytes, 0)?;
    if (hdr & 0xFFE0_0000) != 0xFFE0_0000 {
        return None;
    }
    let version = ((hdr >> 19) & 0x03) as u8;
    let layer = ((hdr >> 17) & 0x03) as u8;
    if version == 1 || layer != 1 {
        // Require MPEG-1/2/2.5 Layer III.
        return None;
    }
    let br_idx = ((hdr >> 12) & 0x0f) as usize;
    let sr_idx = ((hdr >> 10) & 0x03) as usize;
    if br_idx == 0 || br_idx == 15 || sr_idx == 3 {
        return None;
    }
    let padding = ((hdr >> 9) & 0x01) as usize;
    let channel_mode = ((hdr >> 6) & 0x03) as u8;
    let (channels, channel_layout) = if channel_mode == 3 {
        (1, "mono")
    } else {
        (2, "stereo")
    };

    let (bitrate, sample_rate, samples_per_frame, coeff, side_info_len) = match version {
        3 => (
            BITRATES_V1_L3[br_idx],
            SAMPLE_RATES_V1[sr_idx],
            1152u32,
            144usize,
            if channels == 1 { 17 } else { 32 },
        ),
        2 => (
            BITRATES_V2_L3[br_idx],
            SAMPLE_RATES_V2[sr_idx],
            576u32,
            72usize,
            if channels == 1 { 9 } else { 17 },
        ),
        0 => (
            BITRATES_V2_L3[br_idx],
            SAMPLE_RATES_V25[sr_idx],
            576u32,
            72usize,
            if channels == 1 { 9 } else { 17 },
        ),
        _ => return None,
    };

    let frame_len = (coeff * bitrate as usize) / (sample_rate as usize) + padding;
    if frame_len < 4 {
        return None;
    }

    Some(Mp3FrameHeader {
        version,
        bitrate,
        sample_rate,
        samples_per_frame,
        channels,
        channel_layout,
        frame_len,
        side_info_len,
    })
}

fn probe_mp3<R: Read + Seek>(reader: &mut R, read_music_tags: bool) -> Option<Probe> {
    let file_size = reader.seek(SeekFrom::End(0)).ok()?;
    if file_size < 16 {
        return None;
    }
    reader.seek(SeekFrom::Start(0)).ok()?;

    let mut head = vec![0u8; MP3_INITIAL_READ.min(file_size as usize)];
    let n = read_exact_or_eof(reader, &mut head)?;
    head.truncate(n);
    if head.len() < 16 {
        return None;
    }

    let mut tags = Map::new();
    let mut audio_start = 0u64;

    // 1. Optional ID3v2.3 / ID3v2.4 header.
    if head.starts_with(b"ID3") {
        let ver_major = head[3];
        let flags = head[5];
        if !matches!(ver_major, 3 | 4) {
            return None;
        }
        // Reject unsync, extended header, or unknown flag bits (footer bit 0x10 is v2.4-only).
        let disallowed_flags = if ver_major == 4 { 0xCF } else { 0xDF };
        if (flags & disallowed_flags) != 0 {
            return None;
        }
        let has_footer = ver_major == 4 && (flags & 0x10) != 0;
        let tag_size = read_syncsafe_u32(&head[6..10])? as usize;
        if tag_size > MAX_ID3V2_BYTES {
            return None;
        }
        let total_id3 = 10u64
            .checked_add(tag_size as u64)?
            .checked_add(if has_footer { 10 } else { 0 })?;
        if total_id3 > file_size {
            return None;
        }

        let body_end = 10usize.checked_add(tag_size)?;
        if body_end <= head.len() {
            parse_id3v2_frames(&head[10..body_end], ver_major, read_music_tags, &mut tags)?;
        } else {
            reader.seek(SeekFrom::Start(10)).ok()?;
            let mut id3_body = vec![0u8; tag_size];
            reader.read_exact(&mut id3_body).ok()?;
            parse_id3v2_frames(&id3_body, ver_major, read_music_tags, &mut tags)?;
        }
        audio_start = total_id3;
    }

    // 2. Check trailing APEv2 & optional ID3v1 tag (last 160 bytes).
    let tail_len = file_size.min(160) as usize;
    let tail_start = file_size - tail_len as u64;
    let mut tail_buf = [0u8; 160];
    let tail: &[u8] = if (file_size as usize) <= head.len() {
        &head[tail_start as usize..file_size as usize]
    } else {
        reader.seek(SeekFrom::Start(tail_start)).ok()?;
        reader.read_exact(&mut tail_buf[..tail_len]).ok()?;
        &tail_buf[..tail_len]
    };

    let has_id3v1 = file_size >= audio_start.saturating_add(128)
        && tail_len >= 128
        && &tail[tail_len - 128..tail_len - 125] == b"TAG";

    // Reject trailing APEv2 tags (either at EOF or immediately preceding ID3v1).
    if tail_len >= 32 && &tail[tail_len - 32..tail_len - 24] == b"APETAGEX" {
        return None;
    }
    if has_id3v1 && tail_len >= 160 && &tail[0..8] == b"APETAGEX" {
        return None;
    }
    if has_id3v1 && read_music_tags {
        parse_id3v1_tags(&tail[tail_len - 128..tail_len], &mut tags);
    }

    // 3. Read frame window starting at `audio_start`.
    let window_len = (file_size.checked_sub(audio_start)?).min(8192) as usize;
    if window_len < 8 {
        return None;
    }
    let window_cow: Cow<'_, [u8]> = if let Ok(start) = usize::try_from(audio_start)
        && let Some(end) = start.checked_add(window_len)
        && end <= head.len()
    {
        Cow::Borrowed(&head[start..end])
    } else {
        reader.seek(SeekFrom::Start(audio_start)).ok()?;
        let mut buf = vec![0u8; window_len];
        reader.read_exact(&mut buf).ok()?;
        Cow::Owned(buf)
    };
    let window = window_cow.as_ref();

    // Stacked ID3v2 headers: defer to ffprobe.
    if window.starts_with(b"ID3") {
        return None;
    }

    // 4. Scan for first valid MPEG Layer III frame followed by a matching second frame.
    let scan_limit = window.len().saturating_sub(4).min(MP3_SYNC_SCAN_LIMIT);
    let mut found: Option<(usize, Mp3FrameHeader, Mp3FrameHeader)> = None;
    for rel in 0..=scan_limit {
        if window[rel] != 0xFF || (window[rel + 1] & 0xE0) != 0xE0 {
            continue;
        }
        let Some(f1) = parse_mp3_frame_header(&window[rel..]) else {
            continue;
        };
        let next_off = match rel.checked_add(f1.frame_len) {
            Some(off) if off + 4 <= window.len() => off,
            _ => continue,
        };
        let Some(f2) = parse_mp3_frame_header(&window[next_off..]) else {
            continue;
        };
        if f2.version == f1.version
            && f2.sample_rate == f1.sample_rate
            && f2.channels == f1.channels
        {
            found = Some((rel, f1, f2));
            break;
        }
    }
    let (rel, f1, f2) = found?;
    let first_frame_off = audio_start.checked_add(rel as u64)?;

    // Reject Fraunhofer VBRI header (defer to ffprobe).
    if let Some(vbri) = window.get(rel + 4 + 32..rel + 4 + 36)
        && vbri == b"VBRI"
    {
        return None;
    }

    // 5. Parse Xing / Info header if present inside Frame 1, otherwise CBR estimate.
    let xing_off = rel.checked_add(4)?.checked_add(f1.side_info_len)?;
    let xing_end = rel.checked_add(f1.frame_len)?;
    let (duration_us, bit_rate) = if xing_off + 8 <= xing_end
        && matches!(window.get(xing_off..xing_off + 4), Some(b"Xing" | b"Info"))
    {
        let is_cbr = &window[xing_off..xing_off + 4] == b"Info";
        let flags = read_u32_be(window, xing_off + 4)?;
        if (flags & 0x0001) == 0 {
            return None;
        }
        let mut cursor = xing_off + 8;
        if cursor + 4 > xing_end {
            return None;
        }
        let frames = read_u32_be(window, cursor)?;
        cursor += 4;
        if frames == 0 {
            return None;
        }
        let total_bytes = if (flags & 0x0002) != 0 {
            if cursor + 4 > xing_end {
                return None;
            }
            Some(read_u32_be(window, cursor)?)
        } else {
            None
        };

        let total_samples = u64::from(frames).checked_mul(u64::from(f1.samples_per_frame))?;
        let dur_us = av_rescale_rnd(total_samples, 1_000_000, u64::from(f1.sample_rate as u32))?;
        let br = if is_cbr {
            if f2.bitrate != f1.bitrate {
                return None;
            }
            f1.bitrate
        } else {
            let bytes = total_bytes.filter(|&b| b > 0)?;
            let br_u64 = av_rescale_rnd(
                u64::from(bytes),
                8u64.checked_mul(u64::from(f1.sample_rate as u32))?,
                total_samples,
            )?;
            i32::try_from(br_u64).ok().filter(|&v| v > 0)?
        };
        (dur_us, br)
    } else {
        // CBR without Xing/Info header: verify consistent bitrate across initial frames.
        if f2.bitrate != f1.bitrate {
            return None;
        }
        if let Some(f3_off) = rel.checked_add(f1.frame_len)?.checked_add(f2.frame_len)
            && f3_off + 4 <= window.len()
        {
            let f3 = parse_mp3_frame_header(&window[f3_off..])?;
            if f3.version != f1.version
                || f3.sample_rate != f1.sample_rate
                || f3.channels != f1.channels
                || f3.bitrate != f1.bitrate
            {
                return None;
            }
        }
        let data_bytes = file_size.checked_sub(first_frame_off)?;
        let dur_us = av_rescale_rnd(data_bytes, 8_000_000, u64::from(f1.bitrate as u32))?;
        (dur_us, f1.bitrate)
    };

    let duration_ticks = duration_ticks_from_us(duration_us)?;
    let stream = build_stream_json(
        "Audio",
        0,
        "mp3",
        None,
        false,
        None,
        None,
        None,
        None,
        Some(bit_rate),
        None,
        None,
        Some(f1.channels),
        Some(f1.channel_layout),
        Some(f1.sample_rate),
    );
    let music = if read_music_tags {
        MusicTags::parse(&Value::Object(tags))
    } else {
        MusicTags::default()
    };

    Some(Probe {
        music,
        duration_ticks: Some(duration_ticks),
        streams: serde_json::to_string(&[stream]).ok()?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scan::{DEMUXERS, parse_probe};
    use std::fs::File;
    use std::path::{Path, PathBuf};
    use std::process::Command;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "jelly-probe-test-{}-{}-{}",
                tag,
                std::process::id(),
                uuid::Uuid::new_v4().simple()
            ));
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn run_ffmpeg(args: &[&str]) {
        let status = Command::new("ffmpeg")
            .args(["-nostdin", "-v", "error", "-y"])
            .args(args)
            .status()
            .expect("ffmpeg must be installed");
        assert!(status.success(), "ffmpeg failed: {args:?}");
    }

    fn run_ffprobe_parse(path: &Path, is_audio: bool) -> Probe {
        let mut cmd = Command::new("ffprobe");
        if is_audio {
            cmd.args(["-show_entries", "format_tags"]);
        }
        let output = cmd
            .args([
                "-v",
                "error",
                "-protocol_whitelist",
                "file",
                "-format_whitelist",
                DEMUXERS,
                "-threads",
                "1",
                "-max_streams",
                "128",
                "-show_entries",
                "format=duration:stream=index,codec_type,codec_name,codec_tag_string,extradata_size,width,height,pix_fmt,field_order,profile,bit_rate,bits_per_raw_sample,avg_frame_rate,r_frame_rate,channels,channel_layout,sample_rate:stream_tags=language,title,filename,mimetype,comment:stream_disposition=default,forced,hearing_impaired,attached_pic",
                "-of",
                "json",
                "-i",
            ])
            .arg(path)
            .output()
            .expect("ffprobe must be installed");
        assert!(output.status.success(), "ffprobe failed for {path:?}");
        parse_probe(&output.stdout).expect("parse_probe failed")
    }

    fn assert_parity(path: &Path, container: &str, is_audio: bool) {
        let mut file = File::open(path).unwrap();
        let fast = fast_probe(&mut file, container, is_audio)
            .unwrap_or_else(|| panic!("fast_probe returned None for {path:?}"));
        let expected = run_ffprobe_parse(path, is_audio);

        assert_eq!(
            fast.duration_ticks, expected.duration_ticks,
            "duration_ticks mismatch for {path:?}"
        );
        assert_eq!(
            fast.music, expected.music,
            "music tags mismatch for {path:?}"
        );

        let fast_streams: Value = serde_json::from_str(&fast.streams).unwrap();
        let exp_streams: Value = serde_json::from_str(&expected.streams).unwrap();
        assert_eq!(
            fast_streams, exp_streams,
            "streams mismatch for {path:?}\nfast: {fast_streams:#}\nexpected: {exp_streams:#}"
        );
    }

    #[test]
    fn parity_mp4_h264_aac_variants() {
        let dir = TempDir::new("mp4-h264-aac");

        // 1. Benchmark main: H.264 High + AAC stereo, faststart
        let main = dir.path().join("main.mp4");
        run_ffmpeg(&[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=640x360:rate=30",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=48000",
            "-t",
            "2",
            "-c:v",
            "libx264",
            "-preset",
            "veryfast",
            "-profile:v",
            "high",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
            "-b:a",
            "128k",
            "-ac",
            "2",
            "-movflags",
            "+faststart",
            main.to_str().unwrap(),
        ]);
        assert_parity(&main, "mp4", false);

        // 2. Benchmark filler: H.264 High + AAC mono, faststart
        let filler = dir.path().join("filler.mp4");
        run_ffmpeg(&[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=320x180:rate=24",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=880",
            "-t",
            "2",
            "-c:v",
            "libx264",
            "-preset",
            "veryfast",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
            "-movflags",
            "+faststart",
            filler.to_str().unwrap(),
        ]);
        assert_parity(&filler, "mp4", false);

        // 3. Video-only MP4 with moov at end (non-faststart)
        let video_only = dir.path().join("video_only.mp4");
        run_ffmpeg(&[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=160x90:rate=12",
            "-t",
            "6",
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            video_only.to_str().unwrap(),
        ]);
        assert_parity(&video_only, "mp4", false);

        // 4. NTSC 24000/1001 fractional frame rate + AAC 5.1
        let ntsc = dir.path().join("ntsc.mp4");
        run_ffmpeg(&[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=320x180:rate=24000/1001",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=48000",
            "-t",
            "2.5",
            "-c:v",
            "libx264",
            "-preset",
            "veryfast",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
            "-ac",
            "6",
            ntsc.to_str().unwrap(),
        ]);
        assert_parity(&ntsc, "mp4", false);

        // 5. Multi-track with languages and dispositions
        let multi = dir.path().join("multi.mp4");
        run_ffmpeg(&[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=160x90:rate=24",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=880",
            "-map",
            "0",
            "-map",
            "1",
            "-map",
            "2",
            "-t",
            "1",
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
            "-metadata:s:v:0",
            "language=eng",
            "-metadata:s:a:0",
            "language=jpn",
            "-disposition:a:0",
            "default",
            "-metadata:s:a:1",
            "language=fra",
            "-disposition:a:1",
            "0",
            multi.to_str().unwrap(),
        ]);
        assert_parity(&multi, "mp4", false);
    }

    #[test]
    fn parity_h264_profiles_and_pix_fmts() {
        let dir = TempDir::new("h264-profiles");
        for (name, extra) in [
            (
                "baseline",
                vec!["-profile:v", "baseline", "-pix_fmt", "yuv420p"],
            ),
            ("main", vec!["-profile:v", "main", "-pix_fmt", "yuv420p"]),
            (
                "high_full",
                vec!["-profile:v", "high", "-pix_fmt", "yuvj420p"],
            ),
            (
                "high10",
                vec!["-profile:v", "high10", "-pix_fmt", "yuv420p10le"],
            ),
            (
                "high422",
                vec!["-profile:v", "high422", "-pix_fmt", "yuv422p"],
            ),
            (
                "high444",
                vec!["-profile:v", "high444", "-pix_fmt", "yuv444p"],
            ),
        ] {
            let path = dir.path().join(format!("{name}.mp4"));
            let mut args = vec![
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=160x90:rate=25",
                "-t",
                "1",
                "-c:v",
                "libx264",
            ];
            args.extend(extra);
            args.push(path.to_str().unwrap());
            run_ffmpeg(&args);
            assert_parity(&path, "mp4", false);
        }
    }

    #[test]
    fn parity_hevc_mp4() {
        let dir = TempDir::new("hevc");
        for (name, extra) in [
            (
                "hvc1_main",
                vec![
                    "-c:v",
                    "libx265",
                    "-x265-params",
                    "log-level=error",
                    "-pix_fmt",
                    "yuv420p",
                    "-tag:v",
                    "hvc1",
                ],
            ),
            (
                "hev1_main",
                vec![
                    "-c:v",
                    "libx265",
                    "-x265-params",
                    "log-level=error",
                    "-pix_fmt",
                    "yuv420p",
                ],
            ),
            (
                "hvc1_main10",
                vec![
                    "-c:v",
                    "libx265",
                    "-x265-params",
                    "log-level=error",
                    "-pix_fmt",
                    "yuv420p10le",
                    "-tag:v",
                    "hvc1",
                ],
            ),
            (
                "hvc1_full",
                vec![
                    "-c:v",
                    "libx265",
                    "-x265-params",
                    "log-level=error",
                    "-pix_fmt",
                    "yuv420p",
                    "-color_range",
                    "pc",
                    "-tag:v",
                    "hvc1",
                ],
            ),
        ] {
            let path = dir.path().join(format!("{name}.mp4"));
            let mut args = vec![
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=160x90:rate=24",
                "-t",
                "1",
            ];
            args.extend(extra);
            args.push(path.to_str().unwrap());
            run_ffmpeg(&args);
            assert_parity(&path, "mp4", false);
        }
    }

    #[test]
    fn parity_m4a_audio_and_tags() {
        let dir = TempDir::new("m4a");

        let untagged = dir.path().join("untagged.m4a");
        run_ffmpeg(&[
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=48000",
            "-t",
            "2",
            "-c:a",
            "aac",
            "-ac",
            "2",
            untagged.to_str().unwrap(),
        ]);
        assert_parity(&untagged, "m4a", true);

        let tagged = dir.path().join("tagged.m4a");
        run_ffmpeg(&[
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=44100",
            "-t",
            "1.5",
            "-c:a",
            "aac",
            "-ac",
            "2",
            "-metadata",
            "title=Dawn",
            "-metadata",
            "artist=Blue Sky",
            "-metadata",
            "album=Light",
            "-metadata",
            "album_artist=Blue Sky",
            "-metadata",
            "genre=Dream Pop",
            "-metadata",
            "date=2021",
            "-metadata",
            "disc=1/2",
            "-metadata",
            "track=3/10",
            tagged.to_str().unwrap(),
        ]);
        assert_parity(&tagged, "m4a", true);
    }

    #[test]
    fn parity_flac_untagged_and_tagged() {
        let dir = TempDir::new("flac");

        let untagged = dir.path().join("track.flac");
        run_ffmpeg(&[
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440",
            "-t",
            "2",
            untagged.to_str().unwrap(),
        ]);
        assert_parity(&untagged, "flac", true);

        let tagged = dir.path().join("tagged.flac");
        run_ffmpeg(&[
            "-i",
            untagged.to_str().unwrap(),
            "-c",
            "copy",
            "-metadata",
            "title=Dawn",
            "-metadata",
            "artist=Blue Sky",
            "-metadata",
            "album=Light",
            "-metadata",
            "album_artist=Blue Sky",
            "-metadata",
            "genre=Dream Pop",
            "-metadata",
            "date=2021",
            "-metadata",
            "disc=1",
            "-metadata",
            "track=1",
            tagged.to_str().unwrap(),
        ]);
        assert_parity(&tagged, "flac", true);

        let hi_res = dir.path().join("hires.flac");
        run_ffmpeg(&[
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=96000",
            "-t",
            "1.25",
            "-c:a",
            "flac",
            "-ac",
            "2",
            "-sample_fmt",
            "s32",
            hi_res.to_str().unwrap(),
        ]);
        assert_parity(&hi_res, "flac", true);

        // Multi-channel FLAC with WAVEFORMATEXTENSIBLE_CHANNEL_MASK cleanly falls back to ffprobe.
        let flac_6ch = dir.path().join("sixch.flac");
        run_ffmpeg(&[
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=48000",
            "-t",
            "1",
            "-c:a",
            "flac",
            "-ac",
            "6",
            "-sample_fmt",
            "s16",
            flac_6ch.to_str().unwrap(),
        ]);
        let mut f = File::open(&flac_6ch).unwrap();
        assert!(fast_probe(&mut f, "flac", true).is_none());
    }

    #[test]
    fn fallback_on_cover_art_and_unsupported() {
        let dir = TempDir::new("fallback");

        let cover = dir.path().join("cover.png");
        run_ffmpeg(&[
            "-f",
            "lavfi",
            "-i",
            "color=blue:s=32x32",
            "-frames:v",
            "1",
            cover.to_str().unwrap(),
        ]);

        // FLAC with embedded PICTURE block must return None (falls back to ffprobe).
        let flac_pic = dir.path().join("pic.flac");
        run_ffmpeg(&[
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:d=1",
            "-i",
            cover.to_str().unwrap(),
            "-map",
            "0:a",
            "-map",
            "1:v",
            "-c:a",
            "flac",
            "-c:v",
            "png",
            "-disposition:v",
            "attached_pic",
            flac_pic.to_str().unwrap(),
        ]);
        let mut f = File::open(&flac_pic).unwrap();
        assert!(fast_probe(&mut f, "flac", true).is_none());

        // M4A with covr atom must return None (falls back to ffprobe).
        let m4a_pic = dir.path().join("pic.m4a");
        run_ffmpeg(&[
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:d=1",
            "-i",
            cover.to_str().unwrap(),
            "-map",
            "0:a",
            "-map",
            "1:v",
            "-c:a",
            "aac",
            "-c:v",
            "png",
            "-disposition:v",
            "attached_pic",
            m4a_pic.to_str().unwrap(),
        ]);
        let mut f = File::open(&m4a_pic).unwrap();
        assert!(fast_probe(&mut f, "m4a", true).is_none());

        // Fragmented MP4 must return None.
        let frag = dir.path().join("frag.mp4");
        run_ffmpeg(&[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=160x90:rate=24:d=1",
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            "-movflags",
            "frag_keyframe+empty_moov",
            frag.to_str().unwrap(),
        ]);
        let mut f = File::open(&frag).unwrap();
        assert!(fast_probe(&mut f, "mp4", false).is_none());

        // Truncated / garbage data must return None without panicking.
        let mut garbage = std::io::Cursor::new(b"\x00\x00\x00\x18ftypisom\x00\x00\x00\x01isom");
        assert!(fast_probe(&mut garbage, "mp4", false).is_none());
        let mut flac_bad = std::io::Cursor::new(b"fLaC\x80\x00\x00\x22short");
        assert!(fast_probe(&mut flac_bad, "flac", true).is_none());
    }

    #[test]
    fn parity_mkv_h264_aac_all_common_fps() {
        let dir = TempDir::new("mkv-h264-fps");
        for fps in [
            "12",
            "24",
            "24000/1001",
            "25",
            "30000/1001",
            "30",
            "60",
            "60000/1001",
        ] {
            let name = fps.replace('/', "_");
            let path = dir.path().join(format!("h264_{name}.mkv"));
            run_ffmpeg(&[
                "-f",
                "lavfi",
                "-i",
                &format!("testsrc2=size=160x90:rate={fps}"),
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:sample_rate=48000",
                "-t",
                "1.5",
                "-c:v",
                "libx264",
                "-preset",
                "veryfast",
                "-pix_fmt",
                "yuv420p",
                "-c:a",
                "aac",
                "-ac",
                "2",
                path.to_str().unwrap(),
            ]);
            assert_parity(&path, "mkv", false);
        }

        // Full-range H.264 + AAC 5.1 in MKV
        let full = dir.path().join("full_51.mkv");
        run_ffmpeg(&[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=160x90:rate=24",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=48000",
            "-t",
            "1",
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuvj420p",
            "-c:a",
            "aac",
            "-ac",
            "6",
            full.to_str().unwrap(),
        ]);
        assert_parity(&full, "mkv", false);

        // H.264 10-bit High 10 in MKV
        let h10 = dir.path().join("high10.mkv");
        run_ffmpeg(&[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=160x90:rate=24",
            "-t",
            "1",
            "-c:v",
            "libx264",
            "-profile:v",
            "high10",
            "-pix_fmt",
            "yuv420p10le",
            h10.to_str().unwrap(),
        ]);
        assert_parity(&h10, "mkv", false);
    }

    #[test]
    fn parity_mkv_hevc_opus_flac_subtitles_and_flags() {
        let dir = TempDir::new("mkv-hevc-subs");

        let srt = dir.path().join("sub.srt");
        std::fs::write(&srt, "1\n00:00:00,100 --> 00:00:01,000\nHello world\n").unwrap();
        let ass = dir.path().join("sub.ass");
        std::fs::write(
            &ass,
            "[Script Info]\nScriptType: v4.00+\n\n[V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\nStyle: Default,Arial,20,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:00.10,0:00:01.00,Default,,0,0,0,,Hi ASS\n",
        )
        .unwrap();

        let mkv = dir.path().join("hevc_multi.mkv");
        run_ffmpeg(&[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=160x90:rate=24000/1001",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=48000",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=880:sample_rate=48000",
            "-i",
            srt.to_str().unwrap(),
            "-i",
            ass.to_str().unwrap(),
            "-map",
            "0:v",
            "-map",
            "1:a",
            "-map",
            "2:a",
            "-map",
            "3:s",
            "-map",
            "4:s",
            "-t",
            "1.5",
            "-c:v",
            "libx265",
            "-x265-params",
            "log-level=error",
            "-pix_fmt",
            "yuv420p10le",
            "-c:a:0",
            "libopus",
            "-ac:a:0",
            "6",
            "-c:a:1",
            "flac",
            "-ac:a:1",
            "2",
            "-c:s:0",
            "srt",
            "-c:s:1",
            "ass",
            "-metadata:s:v:0",
            "language=eng",
            "-metadata:s:v:0",
            "title=Main HEVC",
            "-disposition:v:0",
            "default",
            "-metadata:s:a:0",
            "language=jpn",
            "-metadata:s:a:0",
            "title=Japanese 5.1",
            "-disposition:a:0",
            "default",
            "-metadata:s:a:1",
            "language=fra",
            "-metadata:s:a:1",
            "title=French Lossless",
            "-disposition:a:1",
            "0",
            "-metadata:s:s:0",
            "language=eng",
            "-metadata:s:s:0",
            "title=English SDH",
            "-disposition:s:0",
            "forced+hearing_impaired",
            "-metadata:s:s:1",
            "language=spa",
            "-metadata:s:s:1",
            "title=Spanish ASS",
            "-disposition:s:1",
            "0",
            mkv.to_str().unwrap(),
        ]);
        assert_parity(&mkv, "mkv", false);

        // Verify omitted Matroska Language & FlagDefault default to "eng" and true.
        let base = dir.path().join("base.mkv");
        run_ffmpeg(&[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=160x90:rate=24",
            "-t",
            "1",
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            base.to_str().unwrap(),
        ]);
        let mut raw = std::fs::read(&base).unwrap();
        // Replace CRC-32 elements (0xBF 0x84 ....) with Void (0xEC 0x84 ....).
        for i in 0..raw.len().saturating_sub(5) {
            if raw[i] == 0xBF && raw[i + 1] == 0x84 {
                raw[i] = 0xEC;
            }
        }
        // Replace Language="und" (0x22 0xB5 0x9C 0x83 "und") with Void.
        let lang_pat = b"\x22\xb5\x9c\x83und";
        let lang_pos = raw
            .windows(lang_pat.len())
            .position(|w| w == lang_pat)
            .expect("language=und must exist");
        raw[lang_pos..lang_pos + 7].copy_from_slice(b"\xec\x85\x00\x00\x00\x00\x00");
        // Replace FlagDefault=0 (0x88 0x81 0x00) with Void.
        let def_pat = b"\x88\x81\x00";
        let def_pos = raw
            .windows(def_pat.len())
            .position(|w| w == def_pat)
            .expect("FlagDefault=0 must exist");
        raw[def_pos..def_pos + 3].copy_from_slice(b"\xec\x81\x00");

        let omitted = dir.path().join("omitted_defaults.mkv");
        std::fs::write(&omitted, &raw).unwrap();
        assert_parity(&omitted, "mkv", false);
    }

    #[test]
    fn parity_mkv_non_front_tracks_via_seekhead() {
        let dir = TempDir::new("mkv-seekhead");
        let src = dir.path().join("src.mkv");
        run_ffmpeg(&[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=160x90:rate=24",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=48000",
            "-t",
            "1",
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "libopus",
            src.to_str().unwrap(),
        ]);

        // Reassemble a valid MKV with layout: EBML | Segment( SeekHead | Cluster | Info | Tracks ).
        let raw = std::fs::read(&src).unwrap();
        let (ebml_id, after_id) = read_ebml_id(&raw, 0).unwrap();
        assert_eq!(ebml_id, EBML_ID_HEADER);
        let (Some(ebml_sz), ebml_p) = read_ebml_size(&raw, after_id).unwrap() else {
            panic!("known ebml size");
        };
        let seg_off = ebml_p + ebml_sz as usize;
        let (seg_id, after_seg_id) = read_ebml_id(&raw, seg_off).unwrap();
        assert_eq!(seg_id, EBML_ID_SEGMENT);
        let (Some(seg_sz), seg_p) = read_ebml_size(&raw, after_seg_id).unwrap() else {
            panic!("known segment size");
        };
        let seg_end = seg_p + seg_sz as usize;

        let mut info_elem: Option<&[u8]> = None;
        let mut tracks_elem: Option<&[u8]> = None;
        let mut clusters: Vec<&[u8]> = Vec::new();

        let mut cur = seg_p;
        while cur < seg_end {
            let (id, a) = read_ebml_id(&raw, cur).unwrap();
            let (Some(sz), p) = read_ebml_size(&raw, a).unwrap() else {
                panic!("known child size");
            };
            let end = p + sz as usize;
            match id {
                EBML_ID_INFO => info_elem = Some(&raw[cur..end]),
                EBML_ID_TRACKS => tracks_elem = Some(&raw[cur..end]),
                EBML_ID_CLUSTER => clusters.push(&raw[cur..end]),
                _ => {}
            }
            cur = end;
        }
        let info_bytes = info_elem.unwrap();
        let tracks_bytes = tracks_elem.unwrap();
        assert!(!clusters.is_empty());

        fn encode_vint_size_4(len: usize) -> [u8; 4] {
            let v = (len as u32) | 0x1000_0000;
            v.to_be_bytes()
        }
        fn make_seek(id_bytes: [u8; 4], rel_pos: u32) -> Vec<u8> {
            let mut body = Vec::new();
            // SeekID (0x53AB), size 4
            body.extend_from_slice(&[0x53, 0xAB, 0x84]);
            body.extend_from_slice(&id_bytes);
            // SeekPosition (0x53AC), size 4
            body.extend_from_slice(&[0x53, 0xAC, 0x84]);
            body.extend_from_slice(&rel_pos.to_be_bytes());
            let mut elem = vec![0x4D, 0xBB, 0x80 | (body.len() as u8)];
            elem.extend_from_slice(&body);
            elem
        }

        // Compute fixed SeekHead size: 4-byte ID + 4-byte VINT size + 2 fixed-size Seek entries.
        let dummy_sh_body_len = make_seek([0x15, 0x49, 0xA9, 0x66], 0).len()
            + make_seek([0x16, 0x54, 0xAE, 0x6B], 0).len();
        let sh_total_len = 4 + 4 + dummy_sh_body_len;
        let clusters_len: usize = clusters.iter().map(|c| c.len()).sum();
        let info_rel = (sh_total_len + clusters_len) as u32;
        let tracks_rel = info_rel + info_bytes.len() as u32;

        let mut sh_body = Vec::new();
        sh_body.extend_from_slice(&make_seek([0x15, 0x49, 0xA9, 0x66], info_rel));
        sh_body.extend_from_slice(&make_seek([0x16, 0x54, 0xAE, 0x6B], tracks_rel));
        assert_eq!(sh_body.len(), dummy_sh_body_len);

        let mut seg_body = Vec::new();
        seg_body.extend_from_slice(&[0x11, 0x4D, 0x9B, 0x74]);
        seg_body.extend_from_slice(&encode_vint_size_4(sh_body.len()));
        seg_body.extend_from_slice(&sh_body);
        for c in &clusters {
            seg_body.extend_from_slice(c);
        }
        seg_body.extend_from_slice(info_bytes);
        seg_body.extend_from_slice(tracks_bytes);

        let mut out = Vec::new();
        out.extend_from_slice(&raw[..seg_off]);
        out.extend_from_slice(&[0x18, 0x53, 0x80, 0x67]);
        out.extend_from_slice(&encode_vint_size_4(seg_body.len()));
        out.extend_from_slice(&seg_body);

        let rear = dir.path().join("rear_tracks.mkv");
        std::fs::write(&rear, &out).unwrap();
        assert_parity(&rear, "mkv", false);
    }

    #[test]
    fn fallback_mkv_attachments_tags_and_corrupt() {
        let dir = TempDir::new("mkv-fallback");

        // 1. MKV with attachment must return None (falls back to ffprobe).
        let note = dir.path().join("note.txt");
        std::fs::write(&note, b"font bytes").unwrap();
        let att_mkv = dir.path().join("att.mkv");
        run_ffmpeg(&[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=160x90:rate=24",
            "-t",
            "1",
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            "-attach",
            note.to_str().unwrap(),
            "-metadata:s:t",
            "mimetype=text/plain",
            att_mkv.to_str().unwrap(),
        ]);
        let mut f = File::open(&att_mkv).unwrap();
        assert!(fast_probe(&mut f, "mkv", false).is_none());

        // 2. Tagged MKA (read_music_tags=true) must return None.
        let mka = dir.path().join("song.mka");
        run_ffmpeg(&[
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=48000",
            "-t",
            "1",
            "-c:a",
            "libopus",
            "-metadata",
            "title=Track",
            "-metadata",
            "artist=Artist",
            mka.to_str().unwrap(),
        ]);
        let mut f = File::open(&mka).unwrap();
        assert!(fast_probe(&mut f, "mka", true).is_none());

        // 3. MKV with unsupported codec (VP9) must return None.
        let webm = dir.path().join("vp9.webm");
        run_ffmpeg(&[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=160x90:rate=24",
            "-t",
            "1",
            "-c:v",
            "libvpx-vp9",
            "-pix_fmt",
            "yuv420p",
            webm.to_str().unwrap(),
        ]);
        let mut f = File::open(&webm).unwrap();
        assert!(fast_probe(&mut f, "webm", false).is_none());

        // 4. Truncated / corrupt MKV must return None without panicking.
        let mut bad1 = std::io::Cursor::new(b"\x1a\x45\xdf\xa3\x84\x42\x82\x81x");
        assert!(fast_probe(&mut bad1, "mkv", false).is_none());
        let mut bad2 =
            std::io::Cursor::new(b"\x1a\x45\xdf\xa3\x9f\x42\x82\x88matroska\x18\x53\x80");
        assert!(fast_probe(&mut bad2, "mkv", false).is_none());
        let mut empty = std::io::Cursor::new(b"");
        assert!(fast_probe(&mut empty, "mkv", false).is_none());
    }

    #[test]
    fn parity_mp3_cbr_vbr_and_tags() {
        let dir = TempDir::new("mp3-parity");

        // 1. CBR 128k 44.1kHz stereo (with Info header)
        let cbr128 = dir.path().join("cbr128.mp3");
        run_ffmpeg(&[
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=44100",
            "-t",
            "2",
            "-c:a",
            "libmp3lame",
            "-b:a",
            "128k",
            "-ac",
            "2",
            cbr128.to_str().unwrap(),
        ]);
        assert_parity(&cbr128, "mp3", true);

        // 2. CBR 192k 48kHz mono
        let cbr192 = dir.path().join("cbr192.mp3");
        run_ffmpeg(&[
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=48000",
            "-t",
            "1.5",
            "-c:a",
            "libmp3lame",
            "-b:a",
            "192k",
            "-ac",
            "1",
            cbr192.to_str().unwrap(),
        ]);
        assert_parity(&cbr192, "mp3", true);

        // 3. CBR 320k 44.1kHz stereo
        let cbr320 = dir.path().join("cbr320.mp3");
        run_ffmpeg(&[
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=44100",
            "-t",
            "2.3",
            "-c:a",
            "libmp3lame",
            "-b:a",
            "320k",
            "-ac",
            "2",
            cbr320.to_str().unwrap(),
        ]);
        assert_parity(&cbr320, "mp3", true);

        // 4. CBR without Xing/Info header (-write_xing 0)
        let noxing = dir.path().join("cbr_noxing.mp3");
        run_ffmpeg(&[
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=44100",
            "-t",
            "2",
            "-c:a",
            "libmp3lame",
            "-b:a",
            "128k",
            "-ac",
            "2",
            "-write_xing",
            "0",
            noxing.to_str().unwrap(),
        ]);
        assert_parity(&noxing, "mp3", true);

        // 5. VBR MPEG-1 stereo (Xing header)
        let vbr1 = dir.path().join("vbr_mpeg1.mp3");
        run_ffmpeg(&[
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=44100",
            "-t",
            "2.1",
            "-c:a",
            "libmp3lame",
            "-q:a",
            "2",
            "-ac",
            "2",
            vbr1.to_str().unwrap(),
        ]);
        assert_parity(&vbr1, "mp3", true);

        // 6. VBR MPEG-2 22.05kHz mono (Xing header)
        let vbr2 = dir.path().join("vbr_mpeg2.mp3");
        run_ffmpeg(&[
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=22050",
            "-t",
            "2",
            "-c:a",
            "libmp3lame",
            "-q:a",
            "4",
            "-ac",
            "1",
            vbr2.to_str().unwrap(),
        ]);
        assert_parity(&vbr2, "mp3", true);

        // 7. ID3v2.3 tagged (Latin-1 + UTF-16 BOM + track/disc N/M + numeric genre)
        let id3v23 = dir.path().join("id3v23.mp3");
        run_ffmpeg(&[
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=44100",
            "-t",
            "1.5",
            "-c:a",
            "libmp3lame",
            "-b:a",
            "128k",
            "-ac",
            "2",
            "-id3v2_version",
            "3",
            "-metadata",
            "title=Café 東京",
            "-metadata",
            "artist=Blue Sky",
            "-metadata",
            "album=Light",
            "-metadata",
            "album_artist=Various Artists",
            "-metadata",
            "genre=(17)",
            "-metadata",
            "date=2021",
            "-metadata",
            "track=3/10",
            "-metadata",
            "disc=1/2",
            id3v23.to_str().unwrap(),
        ]);
        assert_parity(&id3v23, "mp3", true);

        // 8. ID3v2.4 UTF-8 unicode tags
        let id3v24 = dir.path().join("id3v24.mp3");
        run_ffmpeg(&[
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=48000",
            "-t",
            "1.5",
            "-c:a",
            "libmp3lame",
            "-q:a",
            "3",
            "-ac",
            "2",
            "-id3v2_version",
            "4",
            "-metadata",
            "title=東京 Nocturne",
            "-metadata",
            "artist=Björk",
            "-metadata",
            "album=Homogenic",
            "-metadata",
            "genre=Electronic",
            "-metadata",
            "date=1997-09-22",
            "-metadata",
            "track=5",
            "-metadata",
            "disc=2",
            id3v24.to_str().unwrap(),
        ]);
        assert_parity(&id3v24, "mp3", true);

        // 9. Trailing ID3v1-only MP3 (no ID3v2)
        let raw_mp3 = dir.path().join("raw.mp3");
        run_ffmpeg(&[
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=44100",
            "-t",
            "1.5",
            "-c:a",
            "libmp3lame",
            "-b:a",
            "128k",
            "-ac",
            "2",
            "-write_xing",
            "0",
            "-id3v2_version",
            "0",
            raw_mp3.to_str().unwrap(),
        ]);
        let mut with_v1 = std::fs::read(&raw_mp3).unwrap();
        let mut v1 = [0u8; 128];
        v1[0..3].copy_from_slice(b"TAG");
        v1[3..9].copy_from_slice(b"MySong");
        v1[33..41].copy_from_slice(b"MyArtist");
        v1[63..70].copy_from_slice(b"MyAlbum");
        v1[93..97].copy_from_slice(b"1999");
        v1[125] = 0;
        v1[126] = 7;
        v1[127] = 17; // Rock
        with_v1.extend_from_slice(&v1);
        let id3v1 = dir.path().join("id3v1.mp3");
        std::fs::write(&id3v1, &with_v1).unwrap();
        assert_parity(&id3v1, "mp3", true);

        // 10. MP3 with >16 KiB ID3v2 padding (exercises out-of-buffer ID3v2 & frame window reads).
        let padded_mp3 = dir.path().join("padded_id3v2.mp3");
        let pad_len = 20 * 1024usize;
        let frame_body = b"\x03Padded Title";
        let frame_len = frame_body.len() as u32;
        let tag_size = (10 + frame_body.len() + pad_len) as u32;
        let mut padded = Vec::new();
        padded.extend_from_slice(b"ID3\x04\x00\x00");
        padded.extend_from_slice(&[
            ((tag_size >> 21) & 0x7f) as u8,
            ((tag_size >> 14) & 0x7f) as u8,
            ((tag_size >> 7) & 0x7f) as u8,
            (tag_size & 0x7f) as u8,
        ]);
        padded.extend_from_slice(b"TIT2");
        padded.extend_from_slice(&[
            ((frame_len >> 21) & 0x7f) as u8,
            ((frame_len >> 14) & 0x7f) as u8,
            ((frame_len >> 7) & 0x7f) as u8,
            (frame_len & 0x7f) as u8,
        ]);
        padded.extend_from_slice(&[0, 0]);
        padded.extend_from_slice(frame_body);
        padded.resize(padded.len() + pad_len, 0);
        padded.extend_from_slice(&std::fs::read(&raw_mp3).unwrap());
        std::fs::write(&padded_mp3, &padded).unwrap();
        assert_parity(&padded_mp3, "mp3", true);
    }

    #[test]
    fn fallback_mp3_apic_ape_and_corrupt() {
        let dir = TempDir::new("mp3-fallback");

        // 1. MP3 with embedded cover art (APIC) must return None.
        let cover = dir.path().join("cover.png");
        run_ffmpeg(&[
            "-f",
            "lavfi",
            "-i",
            "color=red:s=32x32",
            "-frames:v",
            "1",
            cover.to_str().unwrap(),
        ]);
        let pic_mp3 = dir.path().join("pic.mp3");
        run_ffmpeg(&[
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:d=1",
            "-i",
            cover.to_str().unwrap(),
            "-map",
            "0:a",
            "-map",
            "1:v",
            "-c:a",
            "libmp3lame",
            "-c:v",
            "png",
            "-id3v2_version",
            "3",
            "-disposition:v",
            "attached_pic",
            pic_mp3.to_str().unwrap(),
        ]);
        let mut f = File::open(&pic_mp3).unwrap();
        assert!(fast_probe(&mut f, "mp3", true).is_none());

        // 2. MP3 with trailing APEv2 footer must return None.
        let plain = dir.path().join("plain.mp3");
        run_ffmpeg(&[
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:d=1",
            "-c:a",
            "libmp3lame",
            "-b:a",
            "128k",
            "-id3v2_version",
            "0",
            plain.to_str().unwrap(),
        ]);
        let mut ape_data = std::fs::read(&plain).unwrap();
        let mut ape_footer = [0u8; 32];
        ape_footer[0..8].copy_from_slice(b"APETAGEX");
        ape_data.extend_from_slice(&ape_footer);
        let mut ape_cur = std::io::Cursor::new(ape_data);
        assert!(fast_probe(&mut ape_cur, "mp3", true).is_none());

        // 3. Truncated / corrupt MP3 must return None without panicking.
        let mut bad1 = std::io::Cursor::new(b"ID3\x03\x00\x00\x00\x00\x00\x7fshort");
        assert!(fast_probe(&mut bad1, "mp3", true).is_none());
        let mut bad2 = std::io::Cursor::new(b"\xff\xfb\x90\x00not_a_real_mp3_file");
        assert!(fast_probe(&mut bad2, "mp3", true).is_none());
        let mut empty = std::io::Cursor::new(b"");
        assert!(fast_probe(&mut empty, "mp3", true).is_none());
    }
}
