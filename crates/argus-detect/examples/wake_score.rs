//! Scores a 16 kHz s16le mono clip with a wake-word model:
//! `cargo run -p argus-detect --example wake_score -- model.onnx clip.pcm`.
fn main() {
    let a: Vec<String> = std::env::args().collect();
    let bytes = argus_detect::wakeword::open_bytes(std::path::Path::new(&a[1])).unwrap();
    let mut s = argus_detect::wakeword::Spotter::new(&bytes).unwrap();
    let raw = std::fs::read(&a[2]).unwrap();
    let mut pcm: Vec<i16> = vec![0; 16000];
    pcm.extend(
        raw.chunks_exact(2)
            .map(|b| i16::from_le_bytes([b[0], b[1]])),
    );
    pcm.extend(vec![0; 16000]);
    let mut best = 0f32;
    for c in pcm.chunks(512) {
        if let Some(x) = s.feed(c).unwrap() {
            best = best.max(x);
        }
    }
    println!("{best:.3}");
}
