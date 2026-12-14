use crate::scan::{MusicTags, Probe};
use serde_json::{Map, Value, json};
use std::io::{Read, Seek, SeekFrom};

const MAX_MOOV_BYTES: usize = 16 * 1024 * 1024;
const MAX_TOP_BOXES: usize = 64;
const MAX_STREAMS: usize = 128;
const MAX_RBSP_BYTES: usize = 4096;
const MAX_FLAC_BLOCKS: usize = 64;
const MAX_VORBIS_COMMENT_BYTES: usize = 1024 * 1024;

pub(crate) fn fast_probe<R: Read + Seek>(
    reader: &mut R,
    container: &str,
    read_music_tags: bool,
) -> Option<Probe> {
    match container {
        "mp4" | "m4v" | "m4a" | "m4b" | "mov" => probe_isobmff(reader, read_music_tags),
        "flac" => probe_flac(reader, read_music_tags),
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

fn duration_ticks_from_us(us: u64) -> Option<i64> {
    let ticks = i64::try_from(us).ok()?.checked_mul(10)?;
    (ticks >= 0).then_some(ticks)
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
    json!({
        "Type": kind,
        "Index": index,
        "Codec": codec,
        "Title": Value::Null,
        "Language": language,
        "IsDefault": is_default,
        "IsForced": false,
        "IsHearingImpaired": false,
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
}
