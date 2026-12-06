use kvalah_storage::desktop_inventory::{ScanLimits, scan};
use std::{io, path::PathBuf};

fn main() -> io::Result<()> {
    let mut args = std::env::args_os().skip(1);
    let profile = args
        .next()
        .map(PathBuf::from)
        .ok_or_else(|| io::Error::other("a laboratory profile directory is required"))?;
    let marker = profile.join(".kvalah-desktop-lab");
    if !profile.is_absolute()
        || !marker.symlink_metadata()?.is_file()
        || std::fs::read(marker)? != b"kvalah-desktop-lab/1"
    {
        return Err(io::Error::other("laboratory profile marker is required"));
    }
    let default = ScanLimits::default();
    let max_entries = args
        .next()
        .map(|value| {
            value
                .to_str()
                .and_then(|text| text.parse::<usize>().ok())
                .ok_or_else(|| io::Error::other("invalid entry limit"))
        })
        .transpose()?
        .unwrap_or(default.max_entries);
    if args.next().is_some() {
        return Err(io::Error::other("unexpected argument"));
    }
    let value = scan(
        &profile,
        ScanLimits {
            max_entries,
            ..default
        },
    )?;
    println!("{value}");
    Ok(())
}
