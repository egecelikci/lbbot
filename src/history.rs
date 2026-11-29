//! Compressed listening history. A chunk is listens in time order, each stored as
//! timestamp delta, track ID and album ID as varints. Extended chunks also encode exact recording
//! and artist IDs and a source fingerprint. Both formats compress the records using zstd.

use std::io::Read;

use anyhow::{Context, Result, bail};

pub const CHUNK: usize = 4096;
const MAX_RAW: usize = CHUNK * 64;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Entry {
    pub ts: i64,
    pub track: i32,
    /// 0 = no album
    pub album: i32,
    /// Exact recording and artist identities, when provided by ListenBrainz.
    pub recording: i32,
    pub artist: i32,
    /// Stable recording MSID fingerprint for boundary reconciliation. 0 means unavailable.
    pub source: u64,
}

impl Entry {
    pub fn recording_key(&self) -> i32 {
        if self.recording == 0 { self.track } else { self.recording }
    }
}

pub fn encode(entries: &[Entry]) -> Vec<u8> {
    let extended = entries.iter().any(|e| e.recording != 0 || e.artist != 0 || e.source != 0);
    let mut raw = Vec::with_capacity(entries.len() * if extended { 18 } else { 6 });
    let mut prev = 0i64;
    for e in entries {
        put(&mut raw, (e.ts - prev) as u64);
        put(&mut raw, e.track as u64);
        put(&mut raw, e.album as u64);
        if extended {
            put(&mut raw, e.recording as u64);
            put(&mut raw, e.artist as u64);
            put(&mut raw, e.source);
        }
        prev = e.ts;
    }
    let compressed = zstd::bulk::compress(&raw, 3).expect("zstd compress into Vec cannot fail");
    if extended {
        let mut versioned = Vec::with_capacity(compressed.len() + 1);
        // Legacy chunks start with zstd's frame magic, not this format byte.
        versioned.push(1);
        versioned.extend(compressed);
        versioned
    } else {
        compressed
    }
}

pub fn decode(data: &[u8]) -> Result<Vec<Entry>> {
    let extended = data.first() == Some(&1);
    let payload = &data[usize::from(extended)..];
    anyhow::ensure!(!payload.is_empty(), "empty history chunk");
    let mut decoder = zstd::stream::Decoder::new(payload).context("history chunk is not valid zstd")?.take(MAX_RAW as u64 + 1);
    let mut raw = Vec::new();
    decoder.read_to_end(&mut raw).context("history chunk is not valid zstd")?;
    anyhow::ensure!(raw.len() <= MAX_RAW, "history chunk exceeds size limit");
    let mut out = Vec::with_capacity(raw.len() / 6);
    let (mut pos, mut prev) = (0usize, 0i64);
    while pos < raw.len() {
        prev += get(&raw, &mut pos)? as i64;
        let track = get(&raw, &mut pos)? as i32;
        let album = get(&raw, &mut pos)? as i32;
        let mut entry = Entry { ts: prev, track, album, ..Entry::default() };
        if extended {
            entry.recording = get(&raw, &mut pos)? as i32;
            entry.artist = get(&raw, &mut pos)? as i32;
            entry.source = get(&raw, &mut pos)?;
        }
        out.push(entry);
    }
    Ok(out)
}

fn put(buf: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        buf.push(v as u8 | 0x80);
        v >>= 7;
    }
    buf.push(v as u8);
}

fn get(buf: &[u8], pos: &mut usize) -> Result<u64> {
    let mut v = 0u64;
    for shift in (0..64).step_by(7) {
        let Some(&b) = buf.get(*pos) else { bail!("truncated varint") };
        *pos += 1;
        v |= ((b & 0x7f) as u64) << shift;
        if b < 0x80 {
            return Ok(v);
        }
    }
    bail!("varint too long")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_and_size() {
        let entries: Vec<Entry> = (0..CHUNK as i64)
            .map(|i| Entry { ts: 1_700_000_000 + i * 200, track: (i % 300) as i32 + 50_000, album: (i % 40) as i32, ..Entry::default() })
            .collect();
        let data = encode(&entries);
        assert_eq!(decode(&data).unwrap(), entries);
        assert!(data.len() < CHUNK * 4, "{} bytes for {CHUNK} listens", data.len());
        assert!(decode(&encode(&[])).unwrap().is_empty());
    }

    #[test]
    fn extended_v1_roundtrip_and_corruption() {
        let entries = vec![
            Entry { ts: 1_700_000_000, track: 10, album: 2, recording: 0, artist: 55, source: u64::MAX },
            Entry { ts: 1_700_000_000, track: 11, album: 0, recording: 99, artist: 0, source: 1 },
        ];
        assert_eq!(entries[0].recording_key(), 10);
        assert_eq!(entries[1].recording_key(), 99);
        let enc = encode(&entries);
        assert_eq!(enc[0], 1);
        assert_eq!(decode(&enc).unwrap(), entries);

        assert!(decode(&[]).is_err());
        assert!(decode(&[1]).is_err());
        // Truncated varint inside compressed v1 payload.
        let truncated = zstd::bulk::compress(&[0x80], 3).unwrap();
        let mut bad = vec![1];
        bad.extend(truncated);
        assert!(decode(&bad).is_err());
        // Overlong varint (> 10 continuation bytes).
        let overlong = zstd::bulk::compress(&[0x80; 11], 3).unwrap();
        let mut bad_long = vec![1];
        bad_long.extend(overlong);
        assert!(decode(&bad_long).is_err());
    }
}
