#![no_main]

use std::sync::Arc;

use katz_media::{MAX_INPUT_BYTES, WebmOpusDecoder, WebmVp9Decoder};
use libfuzzer_sys::fuzz_target;

const MAX_DECODED_FRAMES_PER_CODEC: usize = 8;

fuzz_target!(|data: &[u8]| {
    if data.len() as u64 > MAX_INPUT_BYTES {
        return;
    }

    // Both decoders exercise the same immutable input without duplicating it.
    let input = Arc::new(data.to_vec());

    if let Ok(mut decoder) = WebmVp9Decoder::from_shared_bytes(Arc::clone(&input)) {
        for _ in 0..MAX_DECODED_FRAMES_PER_CODEC {
            match decoder.next_frame() {
                Ok(Some(frame)) => drop(frame),
                Ok(None) | Err(_) => break,
            }
        }
    }

    if let Ok(mut decoder) = WebmOpusDecoder::from_shared_bytes(input) {
        for _ in 0..MAX_DECODED_FRAMES_PER_CODEC {
            match decoder.next_frame() {
                Ok(Some(frame)) => drop(frame),
                Ok(None) | Err(_) => break,
            }
        }
    }
});
