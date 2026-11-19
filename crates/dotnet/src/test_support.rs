/// Deterministic pseudo-random text for "never panics on garbage" tests.
pub(crate) fn pseudo_random_text(length: usize, seed: u64) -> String {
    let mut state = seed;
    let bytes: Vec<u8> = (0..length)
        .map(|_| {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (state >> 33) as u8
        })
        .collect();
    String::from_utf8_lossy(&bytes).into_owned()
}

/// `text` cut at every `step` bytes (moved back to a character boundary), excluding the full text.
pub(crate) fn truncations(text: &str, step: usize) -> Vec<&str> {
    let mut cuts = Vec::new();
    let mut cut = step;
    while cut < text.len() {
        let mut boundary = cut;
        while !text.is_char_boundary(boundary) {
            boundary -= 1;
        }
        cuts.push(text.get(..boundary).unwrap_or_default());
        cut += step;
    }
    cuts
}

/// What MSBuild does to a `--filter` value before VSTest sees it: `%XX` becomes the byte `XX`.
pub(crate) fn msbuild_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while let Some(byte) = bytes.get(index) {
        let escaped = (*byte == b'%')
            .then(|| text.get(index + 1..index + 3))
            .flatten()
            .and_then(|hex| u8::from_str_radix(hex, 16).ok());
        match escaped {
            Some(value) => {
                decoded.push(value);
                index += 3;
            }
            None => {
                decoded.push(*byte);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&decoded).into_owned()
}
