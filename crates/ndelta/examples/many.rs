//! Encodes and decodes a list of pairs, printing totals.

#![allow(clippy::print_stdout, clippy::unwrap_used, clippy::cast_precision_loss)]

fn main() {
    let list = std::fs::read_to_string(std::env::args().nth(1).unwrap()).unwrap();
    let pairs: Vec<(Vec<u8>, Vec<u8>)> = list
        .lines()
        .map(|p| {
            (
                std::fs::read(format!("{p}.base")).unwrap(),
                std::fs::read(format!("{p}.new")).unwrap(),
            )
        })
        .collect();
    let rounds: u32 = std::env::var("ROUNDS")
        .ok()
        .map_or(1, |r| r.parse().unwrap());
    let enc_rounds = if std::env::var_os("DEC_ONLY").is_some() {
        1
    } else {
        rounds
    };
    // LOAD=<dir>: decode the deltas SAVE=<dir> wrote, for profiles of decoding alone.
    if let Ok(dir) = std::env::var("LOAD") {
        decode_saved(&pairs, &dir, rounds);
        return;
    }
    let t = std::time::Instant::now();
    let mut total = 0;
    for _ in 0..enc_rounds {
        total = 0;
        for (base, new) in &pairs {
            total += ndelta::encode(base, new).len();
        }
    }
    let enc = t.elapsed() / enc_rounds;
    if std::env::var_os("NODEC").is_some() {
        println!("delta {total} enc {enc:?}");
        return;
    }
    let deltas: Vec<Vec<u8>> = pairs.iter().map(|(b, n)| ndelta::encode(b, n)).collect();
    save_deltas(&deltas);
    let dec = if std::env::var_os("COLD").is_some() {
        // Each decode right after encoding its pair, as deltabench times it: caches hold the
        // encoder's data, not the decoder's.
        let mut dec = std::time::Duration::ZERO;
        for _ in 0..rounds {
            for ((base, new), delta) in pairs.iter().zip(&deltas) {
                std::hint::black_box(ndelta::encode(base, new));
                let t = std::time::Instant::now();
                std::hint::black_box(ndelta::decode(base, delta).unwrap());
                dec += t.elapsed();
            }
        }
        dec / rounds
    } else {
        let t = std::time::Instant::now();
        for _ in 0..rounds {
            for ((base, _), delta) in pairs.iter().zip(&deltas) {
                std::hint::black_box(ndelta::decode(base, delta).unwrap());
            }
        }
        t.elapsed() / rounds
    };
    for ((base, new), delta) in pairs.iter().zip(&deltas) {
        assert!(
            ndelta::decode(base, delta).unwrap() == *new,
            "roundtrip failed"
        );
    }
    if std::env::var_os("SLOWEST").is_some() {
        let mut times: Vec<(std::time::Duration, usize, usize, &str)> = pairs
            .iter()
            .zip(list.lines())
            .map(|((b, n), name)| {
                let t = std::time::Instant::now();
                let d = ndelta::encode(b, n).len();
                (t.elapsed(), n.len(), d, name)
            })
            .collect();
        times.sort();
        for (t, n, d, name) in times.iter().rev().take(12) {
            println!("{t:>12?} new {n:>8} delta {d:>7} {name}");
        }
    }
    if let Ok(path) = std::env::var("PERFILE") {
        let sizes: Vec<String> = deltas.iter().map(|d| d.len().to_string()).collect();
        std::fs::write(path, sizes.join("\n") + "\n").unwrap();
    }
    if std::env::var_os("LAYOUTS").is_some() {
        let mut by_layout = std::collections::BTreeMap::<String, (usize, usize, usize)>::new();
        for ((_, new), delta) in pairs.iter().zip(&deltas) {
            let e = by_layout.entry(layout_of(delta)).or_default();
            e.0 += 1;
            e.1 += new.len();
            e.2 += delta.len();
        }
        for (layout, (count, new, delta)) in by_layout {
            println!("{layout:>10}: {count} pairs, new {new}, delta {delta}");
        }
    }

    let bytes: usize = pairs.iter().map(|p| p.1.len()).sum();
    println!(
        "delta {total} enc {enc:?} ({:.0} MB/s) dec {dec:?} ({:.0} MB/s)",
        bytes as f64 / enc.as_secs_f64() / 1e6,
        bytes as f64 / dec.as_secs_f64() / 1e6
    );
}

/// SAVE=<dir>: writes the deltas there for LOAD.
fn save_deltas(deltas: &[Vec<u8>]) {
    let Ok(dir) = std::env::var("SAVE") else {
        return;
    };
    std::fs::create_dir_all(&dir).unwrap();
    for (i, delta) in deltas.iter().enumerate() {
        std::fs::write(format!("{dir}/{i}.d"), delta).unwrap();
    }
}

fn decode_saved(pairs: &[(Vec<u8>, Vec<u8>)], dir: &str, rounds: u32) {
    let deltas: Vec<Vec<u8>> = (0..pairs.len())
        .map(|i| std::fs::read(format!("{dir}/{i}.d")).unwrap())
        .collect();
    let t = std::time::Instant::now();
    for _ in 0..rounds {
        for ((base, _), delta) in pairs.iter().zip(&deltas) {
            std::hint::black_box(ndelta::decode(base, delta).unwrap());
        }
    }
    let dec = t.elapsed() / rounds;
    let total: usize = deltas.iter().map(Vec::len).sum();
    println!("delta {total} dec {dec:?}");
}

fn varint(data: &[u8], pos: &mut usize) -> u64 {
    let mut value = 0;
    for shift in (0..64).step_by(7) {
        let byte = data[*pos];
        *pos += 1;
        value |= u64::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            break;
        }
    }
    value
}

/// Layout of a delta: splice, inline, separated, fast, or for a segmented one the layouts
/// of its segments.
fn layout_of(delta: &[u8]) -> String {
    const NAMES: [&str; 4] = ["inline", "separated", "segmented", "fast"];
    let mut pos = 1;
    let head = varint(delta, &mut pos);
    if head & 1 == 1 {
        return "splice".into();
    }
    let layout = (head >> 1) & 3;
    if layout != 2 {
        return NAMES[layout as usize].into();
    }
    let log = varint(delta, &mut pos);
    let _ = log;
    let mut seen = std::collections::BTreeSet::new();
    while pos < delta.len() {
        varint(delta, &mut pos);
        let word = varint(delta, &mut pos);
        seen.insert(NAMES[(word & 3) as usize]);
        pos += usize::try_from(word >> 2).unwrap();
    }
    format!("seg:{}", seen.into_iter().collect::<Vec<_>>().join("+"))
}
