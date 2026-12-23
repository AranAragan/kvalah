use serde::Serialize;
use std::io::{self, Read};

use super::{invalid, require};

#[derive(Serialize)]
pub(super) struct Binary {
    pub cpu_type: u32,
    #[serde(rename = "type")]
    pub kind: u32,
    pub signature: Option<Signature>,
}

#[derive(Serialize)]
pub(super) struct Signature {
    ad_hoc: bool,
    hardened_runtime: bool,
    team_id: Option<String>,
    cms_bytes: u32,
    entitlements: bool,
}

fn word(bytes: &[u8], offset: usize, decode: fn([u8; 4]) -> u32) -> io::Result<u32> {
    let word = bytes
        .get(offset..offset + 4)
        .and_then(|slice| slice.try_into().ok())
        .ok_or_else(|| invalid("truncated Mach-O structure"))?;
    Ok(decode(word))
}

fn signature(blob: &[u8]) -> io::Result<Signature> {
    let be = u32::from_be_bytes;
    let length = word(blob, 4, be)? as usize;
    let count = word(blob, 8, be)? as usize;
    require(
        word(blob, 0, be)? == 0xfade_0cc0
            && (12..=blob.len()).contains(&length)
            && count <= (length - 12) / 8,
        "invalid Mach-O signature",
    )?;
    let blob = &blob[..length];
    let mut directory = None;
    let mut cms = None;
    let mut entitlements = false;
    let (slots, _) = blob[12..12 + count * 8].as_chunks::<8>();
    for slot in slots {
        let kind = word(slot, 0, be)?;
        let offset = word(slot, 4, be)? as usize;
        match kind {
            0 => {
                require(
                    directory.replace(offset).is_none(),
                    "duplicate CodeDirectory",
                )?;
            }
            0x10000 => {
                require(cms.replace(offset).is_none(), "duplicate CMS slot")?;
            }
            5 | 7 => entitlements = true,
            _ => {}
        }
    }
    let directory = directory
        .and_then(|offset| blob.get(offset..))
        .filter(|directory| directory.len() >= 44)
        .ok_or_else(|| invalid("missing CodeDirectory"))?;
    let size = word(directory, 4, be)? as usize;
    let version = word(directory, 8, be)?;
    let flags = word(directory, 12, be)?;
    let identifier = word(directory, 20, be)? as usize;
    require(
        word(directory, 0, be)? == 0xfade_0c02
            && (44..=directory.len()).contains(&size)
            && identifier < size,
        "invalid CodeDirectory",
    )?;
    let team_offset = if version >= 0x20200 && size >= 52 {
        word(directory, 48, be)? as usize
    } else {
        0
    };
    let team_id = if team_offset == 0 {
        None
    } else {
        require(team_offset < size, "invalid CodeDirectory team identifier")?;
        let bytes = &directory[team_offset..size];
        let end = bytes
            .iter()
            .position(|&byte| byte == 0)
            .ok_or_else(|| invalid("unterminated CodeDirectory team identifier"))?;
        Some(
            std::str::from_utf8(&bytes[..end])
                .map_err(io::Error::other)?
                .to_owned(),
        )
    };
    let cms_bytes = if let Some(cms) = cms {
        let bytes = blob.get(cms..).ok_or_else(|| invalid("invalid CMS slot"))?;
        let size = word(bytes, 4, be)?;
        require(
            (8..=bytes.len()).contains(&(size as usize)),
            "invalid CMS slot length",
        )?;
        size - 8
    } else {
        0
    };
    Ok(Signature {
        ad_hoc: flags & 2 != 0,
        hardened_runtime: flags & 0x10000 != 0,
        team_id,
        cms_bytes,
        entitlements,
    })
}

pub(super) fn inspect(input: &mut impl Read, file_size: u64) -> io::Result<Option<Binary>> {
    let mut header = Vec::with_capacity(32);
    input.take(32).read_to_end(&mut header)?;
    if !header.starts_with(&0xfeed_facfu32.to_le_bytes()) {
        return Ok(None);
    }
    require(header.len() == 32, "truncated Mach-O header")?;
    let le = u32::from_le_bytes;
    let cpu_type = word(&header, 4, le)?;
    let kind = word(&header, 12, le)?;
    let count = word(&header, 16, le)? as usize;
    let size = word(&header, 20, le)? as usize;
    require(
        size <= 1 << 20 && count <= size / 8,
        "invalid Mach-O load command table",
    )?;
    let mut commands = vec![0; size];
    input.read_exact(&mut commands)?;
    let mut offset = 0;
    let mut signature_range = None;
    for _ in 0..count {
        let command = word(&commands, offset, le)?;
        let length = word(&commands, offset + 4, le)? as usize;
        require(
            length >= 8 && length <= size - offset,
            "invalid Mach-O load command",
        )?;
        if command == 0x1d {
            require(
                length >= 16 && signature_range.is_none(),
                "invalid Mach-O signature command",
            )?;
            signature_range = Some((
                u64::from(word(&commands, offset + 8, le)?),
                u64::from(word(&commands, offset + 12, le)?),
            ));
        }
        offset += length;
    }
    let signature = if let Some((start, length)) = signature_range {
        let command_end = 32 + commands.len() as u64;
        require(
            (12..=16 << 20).contains(&length)
                && start >= command_end
                && start + length <= file_size,
            "invalid Mach-O signature range",
        )?;
        let skip = start - command_end;
        require(
            io::copy(&mut input.take(skip), &mut io::sink())? == skip,
            "truncated Mach-O signature offset",
        )?;
        let mut blob = vec![0; length as usize];
        input.read_exact(&mut blob)?;
        Some(signature(&blob)?)
    } else {
        None
    };
    Ok(Some(Binary {
        cpu_type,
        kind,
        signature,
    }))
}
