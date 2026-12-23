#![no_main]

use std::sync::Arc;

use katz_media::{MAX_INPUT_BYTES, WebmOpusDecoder, WebmVp9Decoder};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    if data.len() as u64 > MAX_INPUT_BYTES {
        return;
    }

    let input = Arc::new(data.to_vec());

    // Exercise EBML preflight, demuxer initialization and track discovery.
    // Stop before packet decoding to maximize parser-focused throughput.
    let video = WebmVp9Decoder::from_shared_bytes(Arc::clone(&input));
    drop(video);

    let audio = WebmOpusDecoder::from_shared_bytes(input);
    drop(audio);
});
