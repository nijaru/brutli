#[path = "../../benches/fixtures/generated.rs"]
mod generated;

use std::io::{Read, Write};
use std::time::Instant;

fn main() {
    let args: Vec<_> = std::env::args().collect();
    if args[1] == "fixtures" {
        use generated::*;
        for (name, data) in [
            ("html", html()),
            ("css", css()),
            ("json", json()),
            ("javascript", javascript()),
            ("font", font()),
            ("binary", structured_binary()),
            ("noise", incompressible()),
            ("small", small()),
        ] {
            std::fs::write(name, data).unwrap();
        }
        return;
    }
    let quality = args[2].parse().unwrap();
    let count: usize = args[3].parse().unwrap();
    let size = args[4].parse().unwrap();
    let mut input = Vec::new();
    std::io::stdin().read_to_end(&mut input).unwrap();
    let mut encoder = None;
    let mut dst = Vec::new();
    let mut times = Vec::with_capacity(count);
    for i in 0..count {
        let start = Instant::now();
        let fresh;
        let out = match args[1].as_str() {
            "reset" => {
                let enc = if i == 0 {
                    dst.resize(input.len() * 2 + 1024, 0);
                    encoder.insert(
                        brutli::Encoder::with_options(brutli::EncoderOptions {
                            quality,
                            ..Default::default()
                        })
                        .unwrap(),
                    )
                } else {
                    let enc = encoder.as_mut().unwrap();
                    enc.reset();
                    enc
                };
                let p = enc.process(&input, &mut dst);
                assert_eq!(p.consumed, input.len());
                let end = enc.finish(&mut dst[p.produced..]);
                assert_eq!(end.status, brutli::Status::Done);
                &dst[..p.produced + end.produced]
            }
            mode => {
                fresh = match mode {
                    "encode" => brutli::compress_with_quality(&input, quality).unwrap(),
                    "decode" => brutli::decompress(&input, size).unwrap(),
                    _ => unreachable!(),
                };
                &fresh[..]
            }
        };
        times.push(start.elapsed().as_nanos());
        std::hint::black_box(out);
        if i + 1 == count {
            std::io::stdout().write_all(out).unwrap();
        }
    }
    for time in times {
        eprintln!("{time}");
    }
    #[cfg(target_os = "linux")]
    for line in std::fs::read_to_string("/proc/self/status")
        .unwrap()
        .lines()
    {
        if line.starts_with("VmHWM:") {
            eprintln!("{line}");
        }
    }
}
