//! Explicit hardware probe for an Apple Silicon notebook with a built-in battery.
fn main() -> Result<(), &'static str> {
    let activity = kvalah_platform::apple_activity();
    let on_battery = activity.on_battery.ok_or("Unknown power source")?;
    let percentage = activity
        .battery_pct
        .filter(|percentage| (0.0..=100.0).contains(percentage))
        .ok_or("No valid internal battery reading")?;
    println!("battery_pct={percentage} on_battery={on_battery}");
    Ok(())
}
