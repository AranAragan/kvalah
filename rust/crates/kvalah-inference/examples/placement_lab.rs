//! Local oracle bridge only. No listeners and no execution rights.
use kvalah_inference::placement::{Device, Model, plan};
use std::io::{self, Read};
fn main() -> Result<(), Box<dyn std::error::Error>> {
    const MAX: u64 = 4 * 1024 * 1024;
    let mut input = Vec::new();
    io::stdin().take(MAX + 1).read_to_end(&mut input)?;
    if input.len() as u64 > MAX {
        return Err("inventory too large".into());
    }
    let (model, devices): (Model, Vec<Device>) = serde_json::from_slice(&input)?;
    let result = plan(&model, &devices).map_err(|_| "no compatible pipeline")?;
    result
        .revalidate(&model, &devices)
        .map_err(|_| "stale plan")?;
    println!("{}", serde_json::to_string(&result)?);
    Ok(())
}
