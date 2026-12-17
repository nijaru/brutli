use std::fs::File;
use std::io::{Read, Seek, SeekFrom};

pub fn file(name: &str) -> Vec<u8> {
    std::fs::read(format!("google-brotli/tests/testdata/{name}"))
        .unwrap_or_else(|error| panic!("failed to read {name}: {error}"))
}

pub fn binast(offset: u64, length: usize) -> Vec<u8> {
    let mut file = File::open("google-brotli/tests/testdata/bb.binast").unwrap();
    file.seek(SeekFrom::Start(offset)).unwrap();
    let mut bytes = vec![0; length];
    file.read_exact(&mut bytes).unwrap();
    bytes
}
