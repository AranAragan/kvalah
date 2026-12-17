#![forbid(unsafe_code)]
fn main() -> std::io::Result<()> {
    let result = kvalah_memory_lab::cli();
    if let Some(end) = result
        .as_ref()
        .err()
        .and_then(kvalah_memory_lab::observed_peer_end)
    {
        println!("{}", serde_json::json!({"peer_ended": format!("{end:?}")}));
    }
    result
}
