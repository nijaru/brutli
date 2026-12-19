//! Reproducible valid-stream interoperability campaign. Run explicitly with
//! cargo test --release --test valid_campaign -- --ignored --nocapture.
use std::io::{BufReader, Cursor, Read};

use brutli::{Decoder, DecoderReader, Encoder, EncoderMode, EncoderOptions, Status};

fn source(i: usize, opts: EncoderOptions, rand: &mut impl FnMut(usize) -> usize) -> Vec<u8> {
    let text = include_bytes!("../benches/fixtures/real/pg11-images.html");
    // Include fragment boundaries, short tails and a mix of literal distributions.
    let n = match i % 32 {
        0 if opts.quality < 2 => (1 << opts.window_bits.min(16)) + rand(4096),
        1 => rand(16384),
        2 => 0,
        3 => rand(16),
        4 => 4095 + rand(3),
        _ => rand(1024),
    };
    let start = rand(text.len() - n);
    let mut src = text[start..start + n].to_vec();
    match rand(5) {
        0 => src.fill(rand(256) as u8),
        1 => {
            for x in &mut src {
                *x = rand(256) as u8;
            }
        }
        2 => {
            for x in &mut src {
                *x = rand(8) as u8;
            }
        }
        3 if n > 64 => {
            let period = rand(63) + 1;
            for j in period..n {
                src[j] = src[j % period];
            }
        }
        _ => {}
    }
    src
}

fn encode(src: &[u8], opts: EncoderOptions, rand: &mut impl FnMut(usize) -> usize) -> Vec<u8> {
    let mut enc = Encoder::with_options(opts).unwrap();
    let mut data = vec![];
    let mut buf = [0; 4096];
    for mut chunk in src.chunks(1 + rand(2048)) {
        let mut size = rand(buf.len());
        while !chunk.is_empty() {
            let p = enc.process(chunk, &mut buf[..size]);
            assert!(size == 0 || p.consumed + p.produced > 0);
            data.extend_from_slice(&buf[..p.produced]);
            chunk = &chunk[p.consumed..];
            size = buf.len();
        }
    }
    loop {
        let size = 1 + rand(4095);
        let p = enc.finish(&mut buf[..size]);
        data.extend_from_slice(&buf[..p.produced]);
        if p.status == Status::Done {
            break;
        }
        assert!(p.produced > 0);
    }
    data
}

fn check_reader(
    mut data: Vec<u8>,
    src: &[u8],
    window_bits: u8,
    rand: &mut impl FnMut(usize) -> usize,
) {
    let mut buf = [0; 2048];
    data.extend_from_slice(b"next frame");
    let inner = BufReader::with_capacity(1 + rand(1024), Cursor::new(data));
    let mut r = DecoderReader::with_decoder(
        inner,
        Decoder::with_limits(brutli::DecoderLimits {
            max_output_size: src.len(),
            max_window_bits: window_bits,
        }),
    );
    let mut pos = 0;
    loop {
        let len = 1 + rand(2048);
        let got = r.read(&mut buf[..len]).unwrap();
        if got == 0 {
            break;
        }
        assert_eq!(&src[pos..pos + got], &buf[..got]);
        pos += got;
    }
    assert_eq!(pos, src.len());
    let mut tail = vec![];
    r.into_inner().read_to_end(&mut tail).unwrap();
    assert_eq!(tail, b"next frame");
}

fn run(seed: u64) {
    let count = 500_000;
    let mut rng = seed;
    let mut rand = |n: usize| {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        (rng % n as u64) as usize
    };
    let mut total = 0;
    let mut wire = 0;
    let mut combinations = [false; 540];

    for i in 0..count {
        let k = rand(540);
        combinations[k] = true;
        let quality = (k % 12) as u8;
        let window_bits = 10 + (k / 12 % 15) as u8;
        let opts = EncoderOptions {
            quality,
            window_bits,
            mode: [EncoderMode::Generic, EncoderMode::Text, EncoderMode::Font][k / 180],
        };

        let src = source(i, opts, &mut rand);
        let n = src.len();
        let data = encode(&src, opts, &mut rand);
        let mut decoded = vec![0; n + 1];
        let info = brotli_decompressor::brotli_decode(&data, &mut decoded);
        assert!(
            matches!(
                info.result,
                brotli_decompressor::BrotliResult::ResultSuccess
            ),
            "{seed} {i} {opts:?}"
        );
        assert!(decoded[..info.decoded_size] == src, "{seed} {i} {opts:?}");

        total += n;
        wire += data.len();
        check_reader(data, &src, window_bits, &mut rand);
    }
    assert!(combinations.into_iter().all(|seen| seen));
    println!("seed {seed} cases {count} source {total} wire {wire}");
}

#[test]
#[ignore = "extended streaming interoperability"]
fn stream_batch_a() {
    run(8_327_901);
}

#[test]
#[ignore = "extended streaming interoperability"]
fn stream_batch_b() {
    run(5_760_237);
}
