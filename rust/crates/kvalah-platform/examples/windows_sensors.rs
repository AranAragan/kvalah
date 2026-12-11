#[cfg(windows)]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    use kvalah_platform::windows_sensors::{NvidiaGpu, activity, memory};

    let uuid = std::env::args()
        .nth(1)
        .ok_or("expected the CUDA UUID reported by PyTorch")?;
    let gpu = NvidiaGpu::open(&uuid)?;
    println!("activity {:?}", activity());
    println!("ram {:?}", memory()?);
    println!("gpu {:?}", gpu.sample()?);
    Ok(())
}

#[cfg(not(windows))]
fn main() {
    eprintln!("This probe requires Windows");
}
