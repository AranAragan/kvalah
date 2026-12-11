use kvalah_daemon::{MAX_FRAME, read_request, serve};
use proptest::prelude::*;
use serde_json::{Value, json};
use std::io::Cursor;

fn frame(value: &Value) -> Vec<u8> {
    let bytes = serde_json::to_vec(value).unwrap();
    let mut raw = (bytes.len() as u32).to_be_bytes().to_vec();
    raw.extend(bytes);
    raw
}

#[test]
fn bounded_strict_requests() {
    let hello = json!({"version":1,"id":1,"command":{"op":"hello","scope":"desktop.read"}});
    let good = frame(&hello);
    assert!(read_request(&mut good.as_slice()).unwrap().is_some());
    for truncated in 1..good.len() {
        assert!(read_request(&mut &good[..truncated]).is_err());
    }
    for bad in [
        json!({"id":0,"version":1,"command":{"op":"state"}}),
        json!({"id":1,"version":1,"command":{"op":"train"}}),
        json!({"id":1,"version":1,"command":{"op":"probe","python":"caller-supplied"}}),
        json!({"id":1,"version":1,"scope":"extra","command":{"op":"state"}}),
    ] {
        assert!(read_request(&mut frame(&bad).as_slice()).is_err());
    }
    assert!(read_request(&mut ((MAX_FRAME + 1) as u32).to_be_bytes().as_slice()).is_err());
}

#[test]
fn handshake_is_mandatory_and_ids_are_single_use() {
    for commands in [
        vec![json!({"version":1,"id":1,"command":{"op":"state"}})],
        vec![json!({"version":2,"id":1,"command":{"op":"hello","scope":"desktop.read"}})],
        vec![json!({"version":1,"id":1,"command":{"op":"hello","scope":"desktop.write"}})],
        vec![
            json!({"version":1,"id":1,"command":{"op":"hello","scope":"desktop.read"}}),
            json!({"version":1,"id":1,"command":{"op":"state"}}),
        ],
    ] {
        let input = commands.iter().flat_map(frame).collect::<Vec<_>>();
        let mut output = Vec::new();
        assert!(
            serve(Cursor::new(input), &mut output, |_, _| panic!(
                "unexpected operation"
            ))
            .is_err()
        );
        assert!(String::from_utf8_lossy(&output).contains("\"ok\":false"));
    }
}

proptest! {
    #[test]
    fn parser_is_total(bytes in prop::collection::vec(any::<u8>(),0..8192)) {
        let _ = read_request(&mut bytes.as_slice());
    }
}
