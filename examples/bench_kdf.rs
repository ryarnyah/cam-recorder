//! Temporary PBKDF2 cost check (not shipped). Run: cargo run --release --example bench_kdf
use std::time::Instant;

fn main() {
    let mut out = [0u8; 32];
    let t = Instant::now();
    pbkdf2::pbkdf2_hmac::<sha2::Sha256>(b"password", b"saltsalt", 310_000, &mut out);
    let per = t.elapsed();
    println!("pbkdf2-hmac-sha256 x310000: {per:?} (one login attempt)");
}
