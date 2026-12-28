use super::RemoteZipEntry;
use crate::{EngineError, Result};
use std::collections::HashMap;
use std::ops::Range;
use std::path::Path;

pub(super) const MAX_TAIL: u64 = 22 + u16::MAX as u64 + 20 + 56;
const MAX_ENTRIES: u64 = 10_000;
const MAX_DIRECTORY: u64 = 16 * 1024 * 1024;
const ZIP64_END_LEN: u64 = 56;
const CD_SIGNATURE: &[u8] = b"PK\x01\x02";
const EOCD_SIGNATURE: &[u8] = b"PK\x05\x06";
const ZIP64_LOCATOR: &[u8] = b"PK\x06\x07";
const ZIP64_END: &[u8] = b"PK\x06\x06";

pub(super) struct End {
    offset: u64,
    legacy_entries: u16,
    legacy_directory_size: u32,
    legacy_directory_offset: u32,
    pub(super) zip64_offset: Option<u64>,
}

pub(super) struct Directory {
    pub(super) range: Range<u64>,
    entries: usize,
}

pub(super) struct Entry {
    pub(super) info: RemoteZipEntry,
    pub(super) raw_name: Vec<u8>,
    pub(super) flags: u16,
    pub(super) bound: u64,
}

pub(super) fn invalid() -> EngineError {
    EngineError::InvalidResponse("invalid or unsupported ZIP structure")
}

impl End {
    pub(super) fn parse(tail: &[u8], total: u64) -> Result<Self> {
        let tail_start = total.checked_sub(tail.len() as u64).ok_or_else(invalid)?;
        let pos = (0..tail.len().saturating_sub(21))
            .rev()
            .find(|&index| {
                tail[index..].starts_with(EOCD_SIGNATURE)
                    && le16(&tail[index..], 20)
                        .is_ok_and(|comment| index + 22 + usize::from(comment) == tail.len())
            })
            .ok_or_else(invalid)?;
        let data = &tail[pos..];
        let legacy_entries = le16(data, 10)?;
        if le16(data, 4)? != 0 || le16(data, 6)? != 0 || le16(data, 8)? != legacy_entries {
            return Err(invalid());
        }
        let legacy_directory_size = le32(data, 12)?;
        let legacy_directory_offset = le32(data, 16)?;
        let offset = tail_start + pos as u64;
        let mut zip64_offset = None;
        if let Some(locator_start) = pos.checked_sub(20) {
            let locator = &tail[locator_start..pos];
            if locator.starts_with(ZIP64_LOCATOR) {
                let start = le64(locator, 8)?;
                if le32(locator, 4)? != 0
                    || le32(locator, 16)? != 1
                    || start
                        .checked_add(ZIP64_END_LEN)
                        .is_none_or(|end| end > offset - 20)
                {
                    return Err(invalid());
                }
                zip64_offset = Some(start);
            }
        }
        if zip64_offset.is_none()
            && (legacy_entries == u16::MAX
                || legacy_directory_size == u32::MAX
                || legacy_directory_offset == u32::MAX)
        {
            return Err(invalid());
        }
        Ok(Self {
            offset,
            legacy_entries,
            legacy_directory_size,
            legacy_directory_offset,
            zip64_offset,
        })
    }

    pub(super) fn directory(&self, zip64: Option<&[u8]>) -> Result<Directory> {
        let (entries, size, offset, bound) = if let Some(start) = self.zip64_offset {
            let header = zip64
                .filter(|header| header.starts_with(ZIP64_END))
                .ok_or_else(invalid)?;
            let length = le64(header, 4)?;
            let entries = le64(header, 32)?;
            let size = le64(header, 40)?;
            let offset = le64(header, 48)?;
            if length < 44
                || start
                    .checked_add(12)
                    .and_then(|position| position.checked_add(length))
                    != Some(self.offset - 20)
                || le32(header, 16)? != 0
                || le32(header, 20)? != 0
                || le64(header, 24)? != entries
                || (self.legacy_entries != u16::MAX && u64::from(self.legacy_entries) != entries)
                || (self.legacy_directory_size != u32::MAX
                    && u64::from(self.legacy_directory_size) != size)
                || (self.legacy_directory_offset != u32::MAX
                    && u64::from(self.legacy_directory_offset) != offset)
            {
                return Err(invalid());
            }
            (entries, size, offset, start)
        } else {
            (
                u64::from(self.legacy_entries),
                u64::from(self.legacy_directory_size),
                u64::from(self.legacy_directory_offset),
                self.offset,
            )
        };
        let end = offset
            .checked_add(size)
            .filter(|&end| end <= bound)
            .ok_or_else(invalid)?;
        if entries > MAX_ENTRIES || size > MAX_DIRECTORY || entries * 46 > size {
            return Err(invalid());
        }
        Ok(Directory {
            range: offset..end,
            entries: entries as usize,
        })
    }
}

impl Directory {
    pub(super) fn parse(&self, mut bytes: &[u8]) -> Result<Vec<Entry>> {
        if bytes.len() as u64 != self.range.end - self.range.start {
            return Err(invalid());
        }
        let mut entries = Vec::with_capacity(self.entries);
        let mut names = HashMap::new();
        for _ in 0..self.entries {
            let header = bytes
                .get(..46)
                .filter(|header| header.starts_with(CD_SIGNATURE))
                .ok_or_else(invalid)?;
            let name_end = 46 + usize::from(le16(header, 28)?);
            let extra_end = name_end + usize::from(le16(header, 30)?);
            let next = extra_end + usize::from(le16(header, 32)?);
            let raw_name = bytes.get(46..name_end).ok_or_else(invalid)?;
            let extra = bytes.get(name_end..extra_end).ok_or_else(invalid)?;
            let flags = le16(header, 8)?;
            let name = decode_name(raw_name, flags)?.replace('\\', "/");
            let directory = name.ends_with('/');
            let path = name.strip_suffix('/').unwrap_or(&name);
            slipstream_protocol::safe_join_under(Path::new(""), path)?;
            if names.insert(path.to_lowercase(), directory).is_some() {
                return Err(invalid());
            }
            let kind = le32(header, 38)? >> 16 & 0o170000;
            if !matches!(kind, 0 | 0o040000 | 0o100000)
                || (kind == 0o040000 && !directory)
                || (kind == 0o100000 && directory)
            {
                return Err(invalid());
            }
            let legacy_size = le32(header, 24)?;
            let legacy_compressed = le32(header, 20)?;
            let legacy_offset = le32(header, 42)?;
            let disk = le16(header, 34)?;
            let mut zip64 = if legacy_size == u32::MAX
                || legacy_compressed == u32::MAX
                || legacy_offset == u32::MAX
                || disk == u16::MAX
            {
                zip64_extra(extra)?.ok_or_else(invalid)?
            } else {
                &[]
            };
            let uncompressed_size = extended_size(legacy_size, &mut zip64)?;
            let compressed_size = extended_size(legacy_compressed, &mut zip64)?;
            let local_header_offset = extended_size(legacy_offset, &mut zip64)?;
            let disk = if disk == u16::MAX {
                le32(zip64, 0)?
            } else {
                u32::from(disk)
            };
            if disk != 0 || (directory && uncompressed_size != 0) {
                return Err(invalid());
            }
            entries.push(Entry {
                info: RemoteZipEntry {
                    name,
                    compressed_size,
                    uncompressed_size,
                    local_header_offset,
                    method: le16(header, 10)?,
                    crc32: le32(header, 16)?,
                },
                raw_name: raw_name.to_vec(),
                flags,
                bound: self.range.start,
            });
            bytes = bytes.get(next..).ok_or_else(invalid)?;
        }
        if !bytes.is_empty()
            && !(bytes.starts_with(b"PK\x05\x05")
                && 6 + usize::from(le16(bytes, 4)?) == bytes.len())
        {
            return Err(invalid());
        }
        for name in names.keys() {
            for (slash, _) in name.match_indices('/') {
                if names.get(&name[..slash]) == Some(&false) {
                    return Err(invalid());
                }
            }
        }
        let mut order: Vec<_> = (0..entries.len()).collect();
        order.sort_unstable_by_key(|&index| entries[index].info.local_header_offset);
        let mut bound = self.range.start;
        for index in order.into_iter().rev() {
            let entry = &mut entries[index];
            entry.bound = bound;
            // The central name must also appear in the local header. Extraction
            // checks the selected entries' exact local extra-field lengths.
            let min_end = entry
                .info
                .local_header_offset
                .checked_add(30 + entry.raw_name.len() as u64)
                .and_then(|end| end.checked_add(entry.info.compressed_size));
            if min_end.is_none_or(|end| end > bound) {
                return Err(EngineError::InvalidResponse("overlapping ZIP entry ranges"));
            }
            bound = entry.info.local_header_offset;
        }
        Ok(entries)
    }
}

impl Entry {
    pub(super) fn needs_local_bounds(&self) -> bool {
        let minimum_end = self.info.local_header_offset
            + 30
            + self.raw_name.len() as u64
            + self.info.compressed_size;
        self.bound - minimum_end < u64::from(u16::MAX)
    }

    pub(super) fn local_lengths(&self, header: &[u8]) -> Result<(u64, u64)> {
        if !header.starts_with(b"PK\x03\x04")
            || le16(header, 6)? != self.flags
            || le16(header, 8)? != self.info.method
            || usize::from(le16(header, 26)?) != self.raw_name.len()
        {
            return Err(invalid());
        }
        let fields_end = self
            .info
            .local_header_offset
            .checked_add(30 + self.raw_name.len() as u64 + u64::from(le16(header, 28)?))
            .ok_or_else(invalid)?;
        let data_end = fields_end
            .checked_add(self.info.compressed_size)
            .filter(|&end| end <= self.bound)
            .ok_or_else(invalid)?;
        Ok((fields_end, data_end))
    }

    pub(super) fn validate_local(&self, header: &[u8], fields: &[u8]) -> Result<()> {
        let extra = fields
            .strip_prefix(&self.raw_name[..])
            .ok_or_else(invalid)?;
        if self.flags & 8 == 0 {
            let legacy_size = le32(header, 22)?;
            let legacy_compressed = le32(header, 18)?;
            let mut extended = if legacy_size == u32::MAX || legacy_compressed == u32::MAX {
                zip64_extra(extra)?.ok_or_else(invalid)?
            } else {
                &[]
            };
            if le32(header, 14)? != self.info.crc32
                || extended_size(legacy_size, &mut extended)? != self.info.uncompressed_size
                || extended_size(legacy_compressed, &mut extended)? != self.info.compressed_size
            {
                return Err(invalid());
            }
        }
        Ok(())
    }
}

fn zip64_extra(mut extra: &[u8]) -> Result<Option<&[u8]>> {
    while !extra.is_empty() {
        let size = usize::from(le16(extra, 2)?);
        let next = extra.get(4..4 + size).ok_or_else(invalid)?;
        if le16(extra, 0)? == 1 {
            return Ok(Some(next));
        }
        extra = &extra[4 + size..];
    }
    Ok(None)
}

fn extended_size(legacy: u32, extra: &mut &[u8]) -> Result<u64> {
    if legacy != u32::MAX {
        return Ok(u64::from(legacy));
    }
    let value = le64(extra, 0)?;
    *extra = &extra[8..];
    Ok(value)
}

pub(super) fn decode_name(bytes: &[u8], flags: u16) -> Result<String> {
    if flags & (1 << 11) != 0 {
        return String::from_utf8(bytes.to_vec()).map_err(|_| invalid());
    }
    // Many archivers emit UTF-8 filenames without setting general-purpose bit 11;
    // prefer valid UTF-8 before falling back to legacy CP437 decoding.
    if let Ok(utf8) = std::str::from_utf8(bytes) {
        return Ok(utf8.to_owned());
    }
    const CP437: &str = "ÇüéâäàåçêëèïîìÄÅÉæÆôöòûùÿÖÜ¢£¥₧ƒáíóúñÑªº¿⌐¬½¼¡«»░▒▓│┤╡╢╖╕╣║╗╝╜╛┐└┴┬├─┼╞╟╚╔╩╦╠═╬╧╨╤╥╙╘╒╓╫╪┘┌█▄▌▐▀αßΓπΣσµτΦΘΩδ∞φε∩≡±≥≤⌠⌡÷≈°∙·√ⁿ²■\u{00a0}";
    let high: Vec<_> = CP437.chars().collect();
    Ok(bytes
        .iter()
        .map(|&byte| {
            if byte < 128 {
                char::from(byte)
            } else {
                high[usize::from(byte - 128)]
            }
        })
        .collect())
}

fn le16(bytes: &[u8], offset: usize) -> Result<u16> {
    Ok(u16::from_le_bytes(word(bytes, offset)?))
}

fn le32(bytes: &[u8], offset: usize) -> Result<u32> {
    Ok(u32::from_le_bytes(word(bytes, offset)?))
}

fn le64(bytes: &[u8], offset: usize) -> Result<u64> {
    Ok(u64::from_le_bytes(word(bytes, offset)?))
}

fn word<const N: usize>(bytes: &[u8], offset: usize) -> Result<[u8; N]> {
    bytes
        .get(offset..offset + N)
        .and_then(|bytes| bytes.try_into().ok())
        .ok_or_else(invalid)
}
