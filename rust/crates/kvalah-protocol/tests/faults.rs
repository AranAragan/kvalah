use kvalah_core::ErrorCode;
use kvalah_protocol::{
    hash::sha256_reader,
    tensors::{Layout, read_header, verify_file},
};
use std::io::{self, Cursor, Read, Seek, SeekFrom};

struct InterruptedRead {
    source: Cursor<Vec<u8>>,
    interrupt_next: bool,
    bytes_per_read: usize,
}

impl Read for InterruptedRead {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if self.interrupt_next {
            self.interrupt_next = false;
            return Err(io::Error::from(io::ErrorKind::Interrupted));
        }
        let size = buffer.len().min(self.bytes_per_read);
        self.source.read(&mut buffer[..size])
    }
}

impl Seek for InterruptedRead {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        self.source.seek(position)
    }
}

#[test]
fn whole_digest_survives_interrupted_short_reads() {
    let payload = vec![42; 131073];
    let expected = kvalah_protocol::hash::sha256(&payload);
    let reader = InterruptedRead {
        source: Cursor::new(payload),
        interrupt_next: true,
        bytes_per_read: 11,
    };
    assert_eq!(sha256_reader(reader).unwrap(), expected);
}

#[test]
fn oversized_headers_fail_before_payload_read() {
    let mut reader = InterruptedRead {
        source: Cursor::new(u64::MAX.to_le_bytes().to_vec()),
        interrupt_next: false,
        bytes_per_read: 1,
    };
    assert_eq!(
        read_header(&mut reader, 1024, Layout::Legacy, 1024)
            .unwrap_err()
            .code,
        ErrorCode::InvalidTensor
    );
    assert_eq!(reader.source.position(), 8);
}

#[test]
fn partial_tensor_payload_never_verifies() {
    let header = br#"{"a.A":{"dtype":"F32","shape":[1],"data_offsets":[0,4]}}"#;
    let mut incomplete = (header.len() as u64).to_le_bytes().to_vec();
    incomplete.extend_from_slice(header);
    incomplete.extend_from_slice(&[0; 3]);
    let reported_size = incomplete.len() as u64 + 1;
    let mut reader = InterruptedRead {
        source: Cursor::new(incomplete),
        interrupt_next: true,
        bytes_per_read: 3,
    };
    assert_eq!(
        verify_file(&mut reader, reported_size, Layout::Legacy, None)
            .unwrap_err()
            .code,
        ErrorCode::InvalidTensor
    );
}

#[test]
fn file_truncated_after_length_check_never_verifies() {
    struct TruncatedAfterProbe(Cursor<Vec<u8>>);

    impl Read for TruncatedAfterProbe {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            self.0.read(buffer)
        }
    }

    impl Seek for TruncatedAfterProbe {
        fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
            let offset = self.0.seek(position)?;
            if position == SeekFrom::End(0) {
                self.0.get_mut().pop();
            }
            Ok(offset)
        }
    }

    let header = br#"{"a.A":{"dtype":"F32","shape":[1],"data_offsets":[0,4]}}"#;
    let mut complete = (header.len() as u64).to_le_bytes().to_vec();
    complete.extend_from_slice(header);
    complete.extend_from_slice(&[0; 4]);
    let size = complete.len() as u64;
    let mut reader = TruncatedAfterProbe(Cursor::new(complete));
    assert_eq!(
        verify_file(&mut reader, size, Layout::Legacy, None)
            .unwrap_err()
            .code,
        ErrorCode::HashMismatch
    );
}
