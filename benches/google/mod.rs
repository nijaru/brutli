unsafe extern "C" {
    fn BrotliEncoderMaxCompressedSize(input_size: usize) -> usize;
    fn BrotliEncoderCompress(
        quality: i32,
        lgwin: i32,
        mode: i32,
        input_size: usize,
        input_buffer: *const u8,
        encoded_size: *mut usize,
        encoded_buffer: *mut u8,
    ) -> i32;
}

pub(super) fn compress(source: &[u8], quality: u32) -> Vec<u8> {
    let quality = i32::try_from(quality).expect("Brotli quality fits c_int");
    let capacity = unsafe {
        // SAFETY: The function only computes an upper bound from the supplied size.
        BrotliEncoderMaxCompressedSize(source.len())
    };
    let mut compressed = vec![0_u8; capacity];
    let mut compressed_size = capacity;
    let result = unsafe {
        // SAFETY: The input pointer is valid for `source.len()` bytes. The output
        // pointer is valid for `capacity` bytes and `compressed_size` supplies
        // that capacity to the linked Google Brotli encoder.
        BrotliEncoderCompress(
            quality,
            22,
            0,
            source.len(),
            source.as_ptr(),
            &mut compressed_size,
            compressed.as_mut_ptr(),
        )
    };
    assert_ne!(result, 0, "linked Google Brotli encoder failed");
    compressed.truncate(compressed_size);
    compressed
}
