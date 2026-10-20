//! One binary per budget: `encoder` links encode and decode, `decoder` decode only, neither
//! links nothing (the empty baseline subtracted from the others).

fn main() {
    let a: Vec<String> = std::env::args().collect();
    if a.len() < 4 {
        return;
    }
    let base = std::fs::read(&a[1]).unwrap_or_default();
    let other = std::fs::read(&a[2]).unwrap_or_default();
    #[cfg(feature = "encoder")]
    let out = ndelta::encode(&base, &other);
    #[cfg(all(feature = "decoder", not(feature = "encoder")))]
    let out = ndelta::decode(&base, &other).unwrap_or_default();
    #[cfg(not(any(feature = "encoder", feature = "decoder")))]
    let out = [base, other].concat();
    let _ = std::fs::write(&a[3], out);
}
